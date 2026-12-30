#!/usr/bin/env bash
set -euo pipefail

# Reproducible apples-to-apples benchmark suite:
#   dprx (multi-thread) vs dprx (thread-per-core) vs nginx (glibc)
#
# Load generator selection (LOADGEN env var):
#   auto         -> uses `oha` if installed (default), otherwise falls back to `dprx-loadgen`
#   oha          -> requires `oha`
#   dprx-loadgen -> uses built-in zero-dependency Rust load generator
#
# CPU pinning (adjust for machines with fewer than 12 cores):
#   cores 0-3  -> proxy under test
#   cores 4-7  -> load generator
#   cores 8-11 -> synthetic Rust upstream(s)

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

DURATION="${DURATION:-15}"
WARMUP="${WARMUP:-3}"
WORKERS="${WORKERS:-4}"
LOADGEN="${LOADGEN:-auto}"
PROXY_CPUS="${PROXY_CPUS:-0-3}"
LOADGEN_CPUS="${LOADGEN_CPUS:-4-7}"
UPSTREAM_CPUS="${UPSTREAM_CPUS:-8-11}"
PROXY_URL="http://127.0.0.1:8080"

DPRX_BIN="${ROOT_DIR}/target/release/dprx"
UPSTREAM_BIN="${ROOT_DIR}/target/release/dprx-bench-upstream"
LOADGEN_BIN="${ROOT_DIR}/target/release/dprx-loadgen"

RESULTS_DIR="${SCRIPT_DIR}/results"
mkdir -p "${RESULTS_DIR}"
OUT_MD="${OUT_MD:-${RESULTS_DIR}/latest.md}"
ulimit -n 65535 2>/dev/null || true

case "${LOADGEN}" in
    auto)
        if command -v oha >/dev/null 2>&1; then
            LOADGEN_MODE="oha"
        else
            LOADGEN_MODE="dprx-loadgen"
        fi
        ;;
    oha)
        if ! command -v oha >/dev/null 2>&1; then
            echo "ERROR: LOADGEN=oha requested, but 'oha' is not installed in PATH." >&2
            exit 1
        fi
        LOADGEN_MODE="oha"
        ;;
    dprx-loadgen)
        LOADGEN_MODE="dprx-loadgen"
        ;;
    *)
        echo "ERROR: invalid LOADGEN='${LOADGEN}' (expected: auto, oha, dprx-loadgen)." >&2
        exit 1
        ;;
esac

if [[ ! -x "${DPRX_BIN}" || ! -x "${UPSTREAM_BIN}" ]] || [[ "${LOADGEN_MODE}" == "dprx-loadgen" && ! -x "${LOADGEN_BIN}" ]]; then
    echo "Building release binaries..."
    (cd "${ROOT_DIR}" && cargo build --release --workspace)
fi

NGINX_MODE="none"
if command -v nginx >/dev/null 2>&1; then
    NGINX_MODE="native"
elif command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1; then
    NGINX_MODE="docker"
    # Use Debian/glibc nginx:stable (NOT alpine/musl) for fair comparison with host glibc.
    if ! docker image inspect nginx:stable >/dev/null 2>&1; then
        echo "Pulling nginx:stable image..."
        docker pull nginx:stable
    fi
fi

LOADGEN_LABEL="${LOADGEN_MODE}"
if [[ "${LOADGEN_MODE}" == "oha" ]]; then
    LOADGEN_LABEL="$(oha --version)"
fi

echo "=== dprx Benchmark Suite ==="
echo "Duration: ${DURATION}s (warmup: ${WARMUP}s) | Workers: ${WORKERS}"
echo "Nginx mode: ${NGINX_MODE} | Load generator: ${LOADGEN_LABEL}"
echo "CPUs: proxy=${PROXY_CPUS}, loadgen=${LOADGEN_CPUS}, upstream=${UPSTREAM_CPUS}"
echo

UP_PIDS=()
PROXY_PID=""
DOCKER_NAME="dprx-bench-nginx-$$"

cleanup() {
    if [[ -n "${PROXY_PID}" ]]; then
        kill "${PROXY_PID}" 2>/dev/null || true
        wait "${PROXY_PID}" 2>/dev/null || true
        PROXY_PID=""
    fi
    docker rm -f "${DOCKER_NAME}" >/dev/null 2>&1 || true
    for pid in "${UP_PIDS[@]}"; do
        kill "${pid}" 2>/dev/null || true
        wait "${pid}" 2>/dev/null || true
    done
    rm -f /tmp/dprx-bench-nginx.pid
}
trap cleanup EXIT

wait_port() {
    local port="$1"
    for _ in $(seq 1 50); do
        if (echo >/dev/tcp/127.0.0.1/"${port}") >/dev/null 2>&1; then
            return 0
        fi
        sleep 0.1
    done
    echo "Timed out waiting for port ${port}" >&2
    return 1
}

start_upstreams() {
    for i in 1 2 3; do
        local port=$((9000 + i))
        taskset -c "${UPSTREAM_CPUS}" "${UPSTREAM_BIN}" \
            --listen "127.0.0.1:${port}" \
            --workers 2 \
            --id "up${i}" >/dev/null 2>&1 &
        UP_PIDS+=($!)
        wait_port "${port}"
    done
}

start_proxy() {
    local target="$1"
    stop_proxy
    case "${target}" in
        dprx-mt)
            RUST_LOG=error taskset -c "${PROXY_CPUS}" "${DPRX_BIN}" \
                -c "${SCRIPT_DIR}/dprx.toml" \
                --runtime multi-thread \
                --workers "${WORKERS}" >/dev/null 2>&1 &
            PROXY_PID=$!
            ;;
        dprx-tpc)
            RUST_LOG=error taskset -c "${PROXY_CPUS}" "${DPRX_BIN}" \
                -c "${SCRIPT_DIR}/dprx.toml" \
                --runtime thread-per-core \
                --workers "${WORKERS}" >/dev/null 2>&1 &
            PROXY_PID=$!
            ;;
        nginx)
            if [[ "${NGINX_MODE}" == "native" ]]; then
                taskset -c "${PROXY_CPUS}" nginx \
                    -c "${SCRIPT_DIR}/nginx.conf" \
                    -g 'daemon off;' >/dev/null 2>&1 &
                PROXY_PID=$!
            else
                docker run -d --rm --name "${DOCKER_NAME}" \
                    --network host \
                    --cpuset-cpus="${PROXY_CPUS}" \
                    --ulimit nofile=65535:65535 \
                    -v "${SCRIPT_DIR}/nginx.conf:/etc/nginx/bench.conf:ro" \
                    nginx:stable nginx -c /etc/nginx/bench.conf -g 'daemon off;' >/dev/null
            fi
            ;;
    esac
    wait_port 8080
    sleep 0.3
}

stop_proxy() {
    if [[ -n "${PROXY_PID}" ]]; then
        kill "${PROXY_PID}" 2>/dev/null || true
        wait "${PROXY_PID}" 2>/dev/null || true
        PROXY_PID=""
    fi
    docker rm -f "${DOCKER_NAME}" >/dev/null 2>&1 || true
    sleep 0.3
}

sample_rss_mb() {
    local target="$1"
    if [[ "${target}" == "nginx" && "${NGINX_MODE}" == "docker" ]]; then
        docker stats --no-stream --format '{{.MemUsage}}' "${DOCKER_NAME}" 2>/dev/null | awk '{print $1}' || echo "n/a"
        return
    fi
    if [[ -n "${PROXY_PID}" && -r "/proc/${PROXY_PID}/status" ]]; then
        local kb
        kb=$(awk '/VmRSS:/ {print $2}' "/proc/${PROXY_PID}/status" 2>/dev/null || echo 0)
        awk -v k="${kb:-0}" 'BEGIN {printf "%.1fMB", k/1024}'
    else
        echo "n/a"
    fi
}

run_load() {
    local path="$1"
    local conns="$2"
    local mode="$3"    # keepalive | close | qps
    local qps_val="${4:-}"

    if [[ "${LOADGEN_MODE}" == "oha" ]]; then
        local oha_extra=()
        if [[ "${mode}" == "close" ]]; then
            oha_extra+=(--disable-keepalive)
        elif [[ "${mode}" == "qps" && -n "${qps_val}" ]]; then
            oha_extra+=(-q "${qps_val}" --latency-correction)
        fi

        if [[ "${WARMUP}" -gt 0 ]]; then
            taskset -c "${LOADGEN_CPUS}" oha \
                -c "${conns}" -z "${WARMUP}s" -w \
                --no-tui --disable-compression --worker-threads 4 \
                --output-format quiet \
                "${oha_extra[@]}" "${PROXY_URL}${path}" >/dev/null 2>&1 || true
        fi

        local raw_json
        raw_json=$(taskset -c "${LOADGEN_CPUS}" oha \
            -c "${conns}" -z "${DURATION}s" -w \
            --no-tui --disable-compression --worker-threads 4 \
            --output-format json \
            "${oha_extra[@]}" "${PROXY_URL}${path}")

        python3 -c '
import json, sys
d = json.loads(sys.argv[1])
s = d["summary"]
lp = d["latencyPercentiles"]
err_dist = d.get("errorDistribution", {}) or {}
status_dist = d.get("statusCodeDistribution", {}) or {}
errors = sum(err_dist.values()) + sum(v for k, v in status_dist.items() if not str(k).startswith("2"))
out = {
    "rps": s["requestsPerSec"],
    "mb_s": s["sizePerSec"] / (1024.0 * 1024.0),
    "p50_ms": lp["p50"] * 1000.0,
    "p95_ms": lp["p95"] * 1000.0,
    "p99_ms": lp["p99"] * 1000.0,
    "p999_ms": lp["p99.9"] * 1000.0,
    "errors": errors,
}
print(json.dumps(out))
' "${raw_json}"
    else
        local extra=()
        if [[ "${mode}" == "close" ]]; then
            extra+=(--close)
        fi
        taskset -c "${LOADGEN_CPUS}" "${LOADGEN_BIN}" \
            --url "${PROXY_URL}${path}" \
            --connections "${conns}" \
            --warmup "${WARMUP}" \
            --duration "${DURATION}" \
            --threads 4 \
            --json \
            "${extra[@]}"
    fi
}

TARGETS=("dprx-mt" "dprx-tpc")
if [[ "${NGINX_MODE}" != "none" ]]; then
    TARGETS+=("nginx")
fi

# Format: name:path:conns:mode[:qps]
SCENARIOS=(
    "small-c64:/small:64:keepalive"
    "small-c256:/small:256:keepalive"
    "64k-c128:/64k:128:keepalive"
    "close-c128:/small:128:close"
    "lb-swrr-c256:/lb:256:keepalive"
)
if [[ "${LOADGEN_MODE}" == "oha" ]]; then
    SCENARIOS+=("qps100k-c128:/small:128:qps:100000")
fi

start_upstreams

{
    echo "| Scenario | Proxy | req/s | MB/s | p50 (ms) | p95 (ms) | p99 (ms) | p99.9 (ms) | Errors | RSS |"
    echo "| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
} > "${OUT_MD}"

cat "${OUT_MD}"

for target in "${TARGETS[@]}"; do
    start_proxy "${target}"
    for sc in "${SCENARIOS[@]}"; do
        IFS=":" read -r name path conns mode qps_val <<< "${sc}"
        json=$(run_load "${path}" "${conns}" "${mode}" "${qps_val:-}")
        rss=$(sample_rss_mb "${target}")
        row=$(python3 -c '
import json, sys
d = json.loads(sys.argv[1])
name, target, rss = sys.argv[2], sys.argv[3], sys.argv[4]
print(f"| `{name}` | `{target}` | {d['\''rps'\'']:,.0f} | {d['\''mb_s'\'']:,.1f} | {d['\''p50_ms'\'']:.3f} | {d['\''p95_ms'\'']:.3f} | {d['\''p99_ms'\'']:.3f} | {d['\''p999_ms'\'']:.3f} | {d['\''errors'\'']} | {rss} |")
' "${json}" "${name}" "${target}" "${rss}")
        echo "${row}"
        echo "${row}" >> "${OUT_MD}"
    done
    stop_proxy
done

echo
echo "Saved results to ${OUT_MD}"
