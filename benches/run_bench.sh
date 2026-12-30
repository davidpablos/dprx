#!/usr/bin/env bash
set -euo pipefail

# Reproducible apples-to-apples benchmark suite:
#   dprx (multi-thread) vs dprx (thread-per-core) vs nginx (glibc) vs rxh (Antonio Sarosi)
#
# CPU pinning (adjust for machines with fewer than 12 cores):
#   cores 0-3  -> proxy under test
#   cores 4-7  -> load generator
#   cores 8-11 -> synthetic Rust upstream(s)
#
# Set INCLUDE_RXH=0 to skip building/running rxh.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

DURATION="${DURATION:-15}"
WARMUP="${WARMUP:-3}"
WORKERS="${WORKERS:-4}"
INCLUDE_RXH="${INCLUDE_RXH:-1}"
PROXY_CPUS="${PROXY_CPUS:-0-3}"
LOADGEN_CPUS="${LOADGEN_CPUS:-4-7}"
UPSTREAM_CPUS="${UPSTREAM_CPUS:-8-11}"
PROXY_URL="http://127.0.0.1:8080"

DPRX_BIN="${ROOT_DIR}/target/release/dprx"
UPSTREAM_BIN="${ROOT_DIR}/target/release/dprx-bench-upstream"
LOADGEN_BIN="${ROOT_DIR}/target/release/dprx-loadgen"
RXH_DIR="${SCRIPT_DIR}/.cache/rxh"
RXH_BIN="${RXH_DIR}/target/release/rxh"
RXH_RUN_DIR="${SCRIPT_DIR}/.cache/rxh-run"

RESULTS_DIR="${SCRIPT_DIR}/results"
mkdir -p "${RESULTS_DIR}"
ulimit -n 65535 2>/dev/null || true

if [[ ! -x "${DPRX_BIN}" || ! -x "${UPSTREAM_BIN}" || ! -x "${LOADGEN_BIN}" ]]; then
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

RXH_READY=0
if [[ "${INCLUDE_RXH}" == "1" ]]; then
    if [[ ! -x "${RXH_BIN}" ]]; then
        echo "Preparing antoniosarosi/rxh benchmark binary..."
        mkdir -p "${SCRIPT_DIR}/.cache"
        if [[ ! -d "${RXH_DIR}" ]]; then
            git clone --depth 1 https://github.com/antoniosarosi/rxh.git "${RXH_DIR}"
        fi
        # Remove obsolete nightly feature gates (both stabilized in Rust 1.70/1.76).
        sed -i '/^#!\[feature(/d' "${RXH_DIR}/src/lib.rs"
        # Isolate rxh from dprx's parent Cargo workspace.
        grep -q '^\[workspace\]' "${RXH_DIR}/Cargo.toml" || printf '\n[workspace]\n' >> "${RXH_DIR}/Cargo.toml"
        (cd "${RXH_DIR}" && cargo build --release)
    fi
    if [[ -x "${RXH_BIN}" ]]; then
        mkdir -p "${RXH_RUN_DIR}"
        cp "${SCRIPT_DIR}/rxh.toml" "${RXH_RUN_DIR}/rxh.toml"
        RXH_READY=1
    fi
fi

LOADGEN_MODE="dprx-loadgen"
if command -v oha >/dev/null 2>&1; then
    LOADGEN_MODE="oha"
elif command -v wrk >/dev/null 2>&1; then
    LOADGEN_MODE="wrk"
fi

echo "=== dprx Benchmark Suite ==="
echo "Duration: ${DURATION}s (warmup: ${WARMUP}s) | Workers: ${WORKERS}"
echo "Nginx mode: ${NGINX_MODE} | rxh: ${RXH_READY} | Load generator: ${LOADGEN_MODE}"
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
        rxh)
            env -C "${RXH_RUN_DIR}" taskset -c "${PROXY_CPUS}" "${RXH_BIN}" >/dev/null 2>&1 &
            PROXY_PID=$!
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
    local mode="$3" # keepalive | close
    local extra=()
    if [[ "${mode}" == "close" ]]; then
        extra+=(--close)
    fi

    # Prefer our built-in JSON loadgen for fully comparable output across environments,
    # unless user explicitly sets USE_EXTERNAL_LOADGEN=1.
    if [[ "${USE_EXTERNAL_LOADGEN:-0}" == "1" && "${LOADGEN_MODE}" == "oha" ]]; then
        local oha_extra=()
        if [[ "${mode}" == "close" ]]; then
            oha_extra+=(--disable-keepalive)
        fi
        taskset -c "${LOADGEN_CPUS}" oha -c "${conns}" -z "${DURATION}s" \
            --output-format json "${oha_extra[@]}" "${PROXY_URL}${path}"
    else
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
if [[ "${RXH_READY}" == "1" ]]; then
    TARGETS+=("rxh")
fi

# Format: name:path:conns:mode
SCENARIOS=(
    "small-c64:/small:64:keepalive"
    "small-c256:/small:256:keepalive"
    "64k-c128:/64k:128:keepalive"
    "close-c128:/small:128:close"
    "lb-swrr-c256:/lb:256:keepalive"
)

start_upstreams

OUT_MD="${RESULTS_DIR}/latest.md"
{
    echo "| Escenario | Proxy | req/s | MB/s | p50 (ms) | p95 (ms) | p99 (ms) | p99.9 (ms) | Errors | RSS |"
    echo "| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
} > "${OUT_MD}"

cat "${OUT_MD}"

for target in "${TARGETS[@]}"; do
    start_proxy "${target}"
    for sc in "${SCENARIOS[@]}"; do
        IFS=":" read -r name path conns mode <<< "${sc}"
        json=$(run_load "${path}" "${conns}" "${mode}")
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
