#!/usr/bin/env bash
# ==============================================================================
# Create Large Tarball from NVIDIA TensorFlow Container
# ==============================================================================
# Pulls nvcr.io/nvidia/tensorflow:22.05-tf1-py3 and exports it directly as a
# multi-threaded zstd-compressed tarball.
#
# Directs ALL Podman storage (root, runroot, and TMPDIR) into the target output
# directory so you do not run out of space on the root or home filesystem.
# ==============================================================================

set -euo pipefail

IMAGE="${IMAGE:-nvcr.io/nvidia/tensorflow:22.05-tf1-py3}"
OUTPUT="${1:-${OUTPUT:-./tmp/tensorflow-22.05.tar.zst}}"
KEEP_STORAGE=0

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
Usage: $0 [OUTPUT_PATH] [OPTIONS]

Arguments:
  OUTPUT_PATH            Destination for compressed tarball (default: ./tmp/tensorflow-22.05.tar.zst)

Options:
  -i, --image <IMAGE>    Container image to pull (default: nvcr.io/nvidia/tensorflow:22.05-tf1-py3)
  -o, --output <PATH>    Alternative way to specify output path.
  --keep-storage         Do not remove intermediate podman layer storage upon completion.
  -h, --help             Show this help message.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        -i|--image) IMAGE="$2"; shift 2 ;;
        -o|--output) OUTPUT="$2"; shift 2 ;;
        --keep-storage) KEEP_STORAGE=1; shift ;;
        -h|--help) usage; exit 0 ;;
        -*) log_error "Unknown option: $1"; usage; exit 1 ;;
        *) OUTPUT="$1"; shift ;;
    esac
done

if ! command -v podman &>/dev/null; then
    log_error "podman is required. Install via: zypper in podman"
    exit 1
fi

if ! command -v zstd &>/dev/null; then
    log_error "zstd is required. Install via: zypper in zstd"
    exit 1
fi

OUTPUT_DIR=$(dirname "${OUTPUT}")
mkdir -p "${OUTPUT_DIR}"
OUTPUT_DIR=$(cd "${OUTPUT_DIR}" && pwd)
OUTPUT_NAME=$(basename "${OUTPUT}")
FINAL_OUTPUT="${OUTPUT_DIR}/${OUTPUT_NAME}"

# Route all Podman layer storage and temp files to the target drive
PODMAN_DIR="${OUTPUT_DIR}/.podman_work_$$"
mkdir -p "${PODMAN_DIR}/root" "${PODMAN_DIR}/runroot" "${PODMAN_DIR}/tmp"
export TMPDIR="${PODMAN_DIR}/tmp"

PODMAN="podman --root ${PODMAN_DIR}/root --runroot ${PODMAN_DIR}/runroot"
CONTAINER_NAME="daetar-export-tf-$$"

cleanup() {
    log_info "Cleaning up temporary container and storage..."
    ${PODMAN} rm -f "${CONTAINER_NAME}" &>/dev/null || true
    if [[ "${KEEP_STORAGE}" -eq 0 ]]; then
        rm -rf "${PODMAN_DIR}" 2>/dev/null || true
    fi
}
trap cleanup EXIT INT TERM

log_step "Configuration"
echo -e "  Container Image: ${BOLD}${IMAGE}${NC}"
echo -e "  Output Tarball:  ${BOLD}${FINAL_OUTPUT}${NC}"
echo -e "  Storage Root:    ${BOLD}${PODMAN_DIR}${NC} (on target disk, avoids root/home space issues)"

log_step "Step 1/3: Pulling container image"
log_info "Downloading layers into ${PODMAN_DIR}..."
${PODMAN} pull "${IMAGE}"

log_step "Step 2/3: Creating container instance"
${PODMAN} create --name "${CONTAINER_NAME}" "${IMAGE}"

log_step "Step 3/3: Exporting and compressing"
log_info "Exporting container and compressing via zstd to '${FINAL_OUTPUT}'..."
${PODMAN} export "${CONTAINER_NAME}" | zstd -T0 -1 -o "${FINAL_OUTPUT}"

SIZE_MB=$(du -m "${FINAL_OUTPUT}" | cut -f1)
SIZE_GB=$(awk "BEGIN {printf \"%.2f\", ${SIZE_MB}/1024}")

log_success "Tarball export complete!"
echo -e "  Location: ${BOLD}${FINAL_OUTPUT}${NC}"
echo -e "  Size:     ${BOLD}${SIZE_MB} MB (${SIZE_GB} GB)${NC}"

echo -e "\nYou can now benchmark deployment with:"
echo -e "  ${BOLD}sudo ./tests/benchmark.sh --tarball ${FINAL_OUTPUT} --target /path/to/target${NC}"
