#!/usr/bin/env bash
# ==============================================================================
# Daetar Deployment Benchmark
# ==============================================================================
# Accurately measures end-to-end deployment time of a large tarball to a target
# directory, comparing Daetar against standard GNU tar with cold cache drops.
# ==============================================================================

set -euo pipefail

DAETAR_BIN="${DAETAR_BIN:-./target/release/daetar}"
TARBALL="${TARBALL:-./tmp/tensorflow-22.05.tar.zst}"
TARGET="${TARGET:-./tmp/daetar-target}"
WORKERS="${WORKERS:-}"
DAETAR_ONLY=0

# Colors
GREEN='\033[0;32m'
BLUE='\033[0;34m'
RED='\033[0;31m'
YELLOW='\033[1;33m'
BOLD='\033[1m'
NC='\033[0m'

log_info()    { echo -e "${BLUE}[INFO]${NC} $*"; }
log_success() { echo -e "${GREEN}[OK]${NC} $*"; }
log_warn()    { echo -e "${YELLOW}[WARN]${NC} $*"; }
log_error()   { echo -e "${RED}[ERROR]${NC} $*" >&2; }
log_step()    { echo -e "\n${BOLD}${BLUE}==>${NC} ${BOLD}$*${NC}"; }

usage() {
    cat <<EOF
Usage: sudo $0 [OPTIONS]

Options:
  --tarball <PATH>  Path to tarball (.tar, .tar.zst, .tar.gz).
                    Default: ./tmp/tensorflow-22.05.tar.zst
  --target <PATH>   Directory where archive will be deployed.
                    Default: ./tmp/daetar-target
  --workers <N>     Override Daetar worker thread pool size.
  --daetar-only     Run only Daetar benchmark (skipping GNU tar).
  --bin <PATH>      Path to Daetar release binary (default: ./target/release/daetar).
  -h, --help        Show this help message.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --tarball)     TARBALL="$2"; shift 2 ;;
        --target)      TARGET="$2"; shift 2 ;;
        --workers)     WORKERS="$2"; shift 2 ;;
        --daetar-only) DAETAR_ONLY=1; shift ;;
        --bin)         DAETAR_BIN="$2"; shift 2 ;;
        -h|--help)     usage; exit 0 ;;
        *) log_error "Unknown option: $1"; usage; exit 1 ;;
    esac
done

if [[ $EUID -ne 0 ]]; then
    log_error "This script requires root privileges to drop filesystem caches (echo 3 > /proc/sys/vm/drop_caches)."
    log_info "Please run with sudo: sudo $0 $*"
    exit 1
fi

if [[ ! -f "${TARBALL}" ]]; then
    log_error "Tarball not found at '${TARBALL}'."
    log_info "Pass an existing archive via: $0 --tarball /path/to/archive.tar.zst"
    exit 1
fi

if [[ ! -x "${DAETAR_BIN}" ]]; then
    log_error "Daetar release binary not found at '${DAETAR_BIN}'."
    log_info "Build with: cargo build --release"
    exit 1
fi

# Ensure target directory exists and is absolute
mkdir -p "${TARGET}"
TARGET=$(cd "${TARGET}" && pwd)

TARBALL_SIZE_MB=$(du -m "${TARBALL}" | cut -f1)
TARBALL_SIZE_GB=$(awk "BEGIN {printf \"%.2f\", ${TARBALL_SIZE_MB}/1024}")
FS_TYPE=$(stat -f -c %T "${TARGET}" 2>/dev/null || echo "unknown")

log_step "Benchmark Setup"
echo -e "  Archive:    ${BOLD}${TARBALL}${NC} (${TARBALL_SIZE_MB} MB / ${TARBALL_SIZE_GB} GB)"
echo -e "  Target Dir: ${BOLD}${TARGET}${NC} (Filesystem: ${BOLD}${FS_TYPE}${NC})"
if [[ -n "${WORKERS}" ]]; then
    echo -e "  Workers:    ${BOLD}${WORKERS}${NC}"
fi

WORKERS_ARG=""
if [[ -n "${WORKERS}" ]]; then
    WORKERS_ARG="--workers ${WORKERS}"
fi

# Determine decompression options
DECOMPRESS_CMD="cat"
TAR_DECOMPRESS_OPT=""

if [[ "${TARBALL}" == *.zst || "${TARBALL}" == *.zstd ]]; then
    TAR_DECOMPRESS_OPT="--zstd"
    DECOMPRESS_CMD="zstd -d -c -T0"
elif [[ "${TARBALL}" == *.gz ]]; then
    TAR_DECOMPRESS_OPT="-z"
    DECOMPRESS_CMD="gzip -d -c"
elif [[ "${TARBALL}" == *.bz2 ]]; then
    TAR_DECOMPRESS_OPT="-j"
    DECOMPRESS_CMD="bzip2 -d -c"
elif [[ "${TARBALL}" == *.xz ]]; then
    TAR_DECOMPRESS_OPT="-J"
    DECOMPRESS_CMD="xz -d -c"
fi

echo -e "\n  ${BOLD}Exact Daetar reproduction command:${NC}"
echo -e "    ${BLUE}${DECOMPRESS_CMD} '${TARBALL}' | '${DAETAR_BIN}' --target '${TARGET}' --stats ${WORKERS_ARG}${NC}\n"

if [[ "${FS_TYPE}" == "tmpfs" || "${FS_TYPE}" == "ramfs" ]]; then
    log_warn "NOTICE: Target directory is on ${FS_TYPE} (RAM). To benchmark physical NVMe/HDD storage, use a persistent path on your disk."
fi

reset_target() {
    log_info "Resetting target directory '${TARGET}'..."
    rm -rf "${TARGET:?}"/* "${TARGET:?}"/.[!.]* "${TARGET:?}"/..?* 2>/dev/null || true
    sync
    sleep 1
}

STATS_DIR=$(mktemp -d /tmp/daetar-bench-stats.XXXXXX)
cleanup() {
    rm -rf "${STATS_DIR}" 2>/dev/null || true
}
trap cleanup EXIT INT TERM

# --- Run 1: GNU tar Baseline ---
TAR_STATS="${STATS_DIR}/stats_gnutar.txt"
if [[ "${DAETAR_ONLY}" -eq 0 ]]; then
    log_step "Run 1/2: Benchmarking GNU tar (internal decompressor)"
    reset_target
    log_info "Dropping kernel caches (cold cache)..."
    sync; echo 3 > /proc/sys/vm/drop_caches

    log_info "Extracting and syncing to disk via GNU tar (${TAR_DECOMPRESS_OPT:-uncompressed})..."
    /usr/bin/time -v -o "${TAR_STATS}" bash -c "tar -C '${TARGET}' ${TAR_DECOMPRESS_OPT} -xf '${TARBALL}' && sync"
fi

# --- Run 2: Daetar ---
log_step "Run 2/2: Benchmarking Daetar"
reset_target
log_info "Dropping kernel caches (cold cache)..."
sync; echo 3 > /proc/sys/vm/drop_caches

DAETAR_STATS="${STATS_DIR}/stats_daetar.txt"

log_info "Extracting and syncing to disk via Daetar pipeline..."
/usr/bin/time -v -o "${DAETAR_STATS}" bash -c "${DECOMPRESS_CMD} '${TARBALL}' | '${DAETAR_BIN}' --target '${TARGET}' --stats ${WORKERS_ARG} && sync"

# --- Comparison Table ---
log_step "Deployment Benchmark Results"
if [[ "${DAETAR_ONLY}" -eq 0 && -f "${TAR_STATS}" ]]; then
    printf "%-25s | %-18s | %-18s\n" "Metric" "GNU tar" "Daetar"
    printf -- "--------------------------+--------------------+--------------------\n"

    gnu_wall=$(grep "Elapsed (wall clock)" "${TAR_STATS}" | awk '{print $NF}')
    daetar_wall=$(grep "Elapsed (wall clock)" "${DAETAR_STATS}" | awk '{print $NF}')

    gnu_cpu=$(grep "Percent of CPU" "${TAR_STATS}" | awk '{print $NF}')
    daetar_cpu=$(grep "Percent of CPU" "${DAETAR_STATS}" | awk '{print $NF}')

    gnu_rss=$(grep "Maximum resident set size" "${TAR_STATS}" | awk '{print $NF}')
    daetar_rss=$(grep "Maximum resident set size" "${DAETAR_STATS}" | awk '{print $NF}')

    printf "%-25s | %-18s | %-18s\n" "Wall Clock Time" "${gnu_wall}" "${daetar_wall}"
    printf "%-25s | %-18s | %-18s\n" "CPU Utilization" "${gnu_cpu}" "${daetar_cpu}"
    printf "%-25s | %-18s | %-18s\n" "Peak RSS (KB)" "${gnu_rss}" "${daetar_rss}"
else
    printf "%-25s | %-18s\n" "Metric" "Daetar"
    printf -- "--------------------------+--------------------\n"
    daetar_wall=$(grep "Elapsed (wall clock)" "${DAETAR_STATS}" | awk '{print $NF}')
    daetar_cpu=$(grep "Percent of CPU" "${DAETAR_STATS}" | awk '{print $NF}')
    daetar_rss=$(grep "Maximum resident set size" "${DAETAR_STATS}" | awk '{print $NF}')
    printf "%-25s | %-18s\n" "Wall Clock Time" "${daetar_wall}"
    printf "%-25s | %-18s\n" "CPU Utilization" "${daetar_cpu}"
    printf "%-25s | %-18s\n" "Peak RSS (KB)" "${daetar_rss}"
fi
