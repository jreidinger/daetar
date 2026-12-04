#!/usr/bin/env bash
set -euo pipefail

# Self-test for Daetar workload generator and tree verification.
# Verifies that:
# 1. Extraction of generated W1 matches canonical expected digest.
# 2. Deleting one file causes verify to fail (exit code 1).
# 3. Modifying one byte in a file causes verify to fail (exit code 1).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
BIN_PATH="${REPO_ROOT}/target/release/daetar"
TEST_DIR="/dev/shm/daetar_selftest_$$"

if [[ ! -x "${BIN_PATH}" ]]; then
    echo "Error: Binary not found at ${BIN_PATH}. Building release..." >&2
    (cd "${REPO_ROOT}" && cargo build --release)
fi

echo "=== Running Workload & Verification Self-Test ==="
rm -rf "${TEST_DIR}"
mkdir -p "${TEST_DIR}"

TARBALL="${TEST_DIR}/W1_test.tar"
EXPECTED="${TARBALL}.expected"
TARGET="${TEST_DIR}/extracted"

trap 'rm -rf "${TEST_DIR}"' EXIT

# 1. Generate workload
python3 "${SCRIPT_DIR}/gen_workloads.py" generate --workload W1 --scale 0.01 --output "${TARBALL}"

# 2. Extract with daetar
mkdir -p "${TARGET}"
"${BIN_PATH}" --target "${TARGET}" < "${TARBALL}"

# 3. Verify clean extraction matches
echo "Verifying clean extraction (expecting success)..."
python3 "${SCRIPT_DIR}/gen_workloads.py" verify --dir "${TARGET}" --expected "${EXPECTED}"

# 4. Delete one file -> verify must fail
SAMPLE_FILE="$(find "${TARGET}" -type f -name "*.txt" | head -n 1 || true)"
echo "Test deletion of ${SAMPLE_FILE}..."
rm -f "${SAMPLE_FILE}"
if python3 "${SCRIPT_DIR}/gen_workloads.py" verify --dir "${TARGET}" --expected "${EXPECTED}" >/dev/null 2>&1; then
    echo "ERROR: Verify passed after file deletion!" >&2
    exit 1
else
    echo "Successfully detected missing file (exit 1)."
fi

# Re-create dummy file so deletion is cleared
touch "${SAMPLE_FILE}"

# 5. Corrupt one byte -> verify must fail
ANOTHER_FILE="$(find "${TARGET}" -type f -name "*.txt" | tail -n 1)"
echo "Test corruption of ${ANOTHER_FILE}..."
echo "x" >> "${ANOTHER_FILE}"
if python3 "${SCRIPT_DIR}/gen_workloads.py" verify --dir "${TARGET}" --expected "${EXPECTED}" >/dev/null 2>&1; then
    echo "ERROR: Verify passed after file corruption!" >&2
    exit 1
else
    echo "Successfully detected content corruption (exit 1)."
fi

echo ""
echo "=== Self-test PASSED: verification strictly detects missing and corrupted files. ==="
