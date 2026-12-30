#!/usr/bin/env bash
set -euo pipefail

# Reproducible apples-to-apples benchmark suite:
#   dprx (multi-thread) vs dprx (thread-per-core) vs nginx (glibc)
#
# Methodology:
#   - Latin-square interleaved rounds (RUNS=3 default) so no proxy always runs
#     cold or heat-soaked, reporting the median across rounds plus spread.
#   - Identical /proc/<pid>/status VmRSS summation across master + all workers
#     for both native processes and Docker containers.
#   - Upstreams pinned to UPSTREAM_CPUS (up1 gets 4 workers so backend never bottlenecks).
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

DURATION="${DURATION:-10}"
WARMUP="${WARMUP:-2}"
RUNS="${RUNS:-3}"
COOLDOWN="${COOLDOWN:-1}"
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
TMP_RUNS="$(mktemp -d)"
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

echo "=== dprx Benchmark Suite (Interleaved Median) ==="
echo "Runs: ${RUNS} | Duration: ${DURATION}s (warmup: ${WARMUP}s, cooldown: ${COOLDOWN}s) | Workers: ${WORKERS}"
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
    rm -rf "${TMP_RUNS}" /tmp/dprx-bench-nginx.pid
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
    # Give up1 (used by all single-backend scenarios) 4 workers so it never bottlenecks.
    local up_workers=(4 2 2)
    for idx in 0 1 2; do
        local i=$((idx + 1))
        local port=$((9000 + i))
        taskset -c "${UPSTREAM_CPUS}" "${UPSTREAM_BIN}" \
            --listen "127.0.0.1:${port}" \
            --workers "${up_workers[$idx]}" \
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

# Symmetrically sums /proc/<pid>/status VmRSS (MB) across master + all workers
# for both native processes and Docker containers (no cgroup page-cache skew).
sample_rss_mb() {
    local target="$1"
    if [[ "${target}" == "nginx" && "${NGINX_MODE}" == "docker" ]]; then
        docker exec "${DOCKER_NAME}" sh -c \
            'awk "/^VmRSS:/ {s+=\$2} END {printf \"%.2f\", s/1024}" /proc/[0-9]*/status 2>/dev/null' \
            2>/dev/null || echo "0.0"
        return
    fi
    if [[ -n "${PROXY_PID}" ]]; then
        local pids=("${PROXY_PID}")
        while IFS= read -r child; do
            [[ -n "${child}" ]] && pids+=("${child}")
        done < <(pgrep -P "${PROXY_PID}" 2>/dev/null || true)

        local total_kb=0
        for p in "${pids[@]}"; do
            if [[ -r "/proc/${p}/status" ]]; then
                local kb
                kb=$(awk '/^VmRSS:/ {print $2}' "/proc/${p}/status" 2>/dev/null || echo 0)
                total_kb=$((total_kb + ${kb:-0}))
            fi
        done
        awk -v k="${total_kb}" 'BEGIN {printf "%.2f", k/1024}'
    else
        echo "0.0"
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

        python3 - "${raw_json}" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
s = d["summary"]
lp = d["latencyPercentiles"]
err_dist = d.get("errorDistribution", {}) or {}
status_dist = d.get("statusCodeDistribution", {}) or {}
errors = sum(err_dist.values()) + sum(
    v for k, v in status_dist.items() if not str(k).startswith("2")
)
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
PY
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
NUM_TARGETS=${#TARGETS[@]}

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

# Interleaved Latin-square execution: outer=scenario, middle=run, inner=rotated targets.
for sc in "${SCENARIOS[@]}"; do
    IFS=":" read -r name path conns mode qps_val <<< "${sc}"
    for run_i in $(seq 1 "${RUNS}"); do
        offset=$(( (run_i - 1) % NUM_TARGETS ))
        for t_idx in $(seq 0 $((NUM_TARGETS - 1))); do
            target="${TARGETS[$(( (t_idx + offset) % NUM_TARGETS ))]}"
            start_proxy "${target}"
            json=$(run_load "${path}" "${conns}" "${mode}" "${qps_val:-}")
            rss_mb=$(sample_rss_mb "${target}")
            stop_proxy

            line=$(python3 - "${json}" "${rss_mb}" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
d["rss_mb"] = float(sys.argv[2])
print(json.dumps(d))
PY
)
            echo "${line}" >> "${TMP_RUNS}/${name}__${target}.jsonl"
            python3 - "${line}" "${run_i}" "${RUNS}" "${name}" "${target}" <<'PY' >&2
import json, sys
d = json.loads(sys.argv[1])
print(f"  [run {sys.argv[2]}/{sys.argv[3]}] {sys.argv[4]:<13} {sys.argv[5]:<9} rps={d['rps']:>9,.0f}  p50={d['p50_ms']:>6.3f}ms  p95={d['p95_ms']:>6.3f}ms  p99={d['p99_ms']:>6.3f}ms  err={d['errors']}  rss={d['rss_mb']:.1f}MB")
PY
            if [[ "${COOLDOWN}" -gt 0 ]]; then
                sleep "${COOLDOWN}"
            fi
        done
    done
done

echo

# Aggregate medians and spread across all runs.
{
    echo "| Scenario | Proxy | req/s (med) | Spread | MB/s | p50 (ms) | p95 (ms) | p99 (ms) | p99.9 (ms) | Errors | RSS |"
    echo "| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
} > "${OUT_MD}"

for sc in "${SCENARIOS[@]}"; do
    IFS=":" read -r name path conns mode qps_val <<< "${sc}"
    for target in "${TARGETS[@]}"; do
        datafile="${TMP_RUNS}/${name}__${target}.jsonl"
        row=$(python3 - "${datafile}" "${name}" "${target}" "${mode}" <<'PY'
import json, statistics, sys

path, name, target, mode = sys.argv[1:5]
with open(path) as f:
    rows = [json.loads(line) for line in f if line.strip()]

med = lambda key: statistics.median(r[key] for r in rows)
rps = med("rps")
mb_s = med("mb_s")
p50 = med("p50_ms")
p95 = med("p95_ms")
p99 = med("p99_ms")
p999 = med("p999_ms")
rss = med("rss_mb")
errors = sum(r["errors"] for r in rows)

if mode == "qps":
    lo = min(r["p99_ms"] for r in rows)
    hi = max(r["p99_ms"] for r in rows)
    spread = f"p99 {lo:.1f}–{hi:.1f}ms"
else:
    lo = min(r["rps"] for r in rows)
    hi = max(r["rps"] for r in rows)
    pct = ((hi - lo) / (2.0 * rps) * 100.0) if rps > 0 else 0.0
    spread = f"±{pct:.1f}%"

print(f"| `{name}` | `{target}` | {rps:,.0f} | {spread} | {mb_s:,.1f} | {p50:.3f} | {p95:.3f} | {p99:.3f} | {p999:.3f} | {errors} | {rss:.1f}MB |")
PY
)
        echo "${row}" >> "${OUT_MD}"
    done
done

cat "${OUT_MD}"
echo
echo "Saved median results (${RUNS} interleaved runs) to ${OUT_MD}"
