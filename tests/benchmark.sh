#!/usr/bin/env bash
# ==============================================================================
# Daetar Real-World Deployment Benchmark
# ==============================================================================
# Measures end-to-end extraction performance comparing Daetar against GNU tar.
# Evaluates two distinct milestones per run:
#   1. Ready Time:   Duration until extractor pipeline exits. All files are visible
#                    and readable in the OS page cache (post-deployment tasks may start).
#                    NOT yet durable against sudden power loss.
#   2. Durable Time: Ready time + syncfs duration. All dirty blocks written to
#                    non-volatile storage media (power-loss safe).
#   3. Sync Tail:    Durable time - ready time. Time kernel background threads spent
#                    writing dirty pages remaining at extractor exit.
# ==============================================================================

set -euo pipefail

# Script directory and repository root
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

# Configuration Defaults
DAETAR_BIN="${DAETAR_BIN:-${REPO_ROOT}/target/release/daetar}"
TARBALLS=()
TARGETS=()
RUNS=5
WARMUP=1
WORKERS=""
DAETAR_ONLY=0
ARCHIVE_CACHE="cold"
VERIFY="quick"
CONFIRM_YES=0
NO_DROP_CACHES=0
OUT_DIR=""
SUMMARIZE_FILE=""

# ANSI Colors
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

Measures real-world deployment times (ready vs durable) comparing Daetar and GNU tar.

Options:
  --tarball <PATH>       Path to archive (repeatable; default: ./tmp/tensorflow-22.05.tar.zst)
  --target <PATH>        Target filesystem directory (repeatable; default: ./tmp/daetar-target)
  --runs <N>             Number of measured interleaved runs per configuration (default: 5)
  --warmup <N>           Number of unmeasured warm-up runs per configuration (default: 1)
  --workers <N>          Override Daetar worker thread pool count (default: auto)
  --bin <PATH>           Path to Daetar release binary (default: ./target/release/daetar)
  --daetar-only          Run only Daetar benchmarks (skipping GNU tar baselines)
  --archive-cache <MODE> Cache state of archive file before run: 'cold' (default) or 'warm'
  --verify <MODE>        Verification level: 'quick' (metadata manifest) or 'full' (file contents sha256)
  --out <DIR>            Directory to preserve CSV results and logs (default: temporary dir)
  --summarize <CSV>      Do not run benchmarks; generate summary report from existing CSV and exit
  -y, --yes              Skip safety confirmation prompt for wiping benchmark target directories
  --no-drop-caches       Unprivileged/test mode: skip drop_caches (warns and degrades cache isolation)
  -h, --help             Show this help message

Interpretation:
  * ready:   Extractor process exit. All files visible in page cache (post-deploy actions may start).
  * durable: ready + syncfs. All dirty data flushed to non-volatile storage (power-loss safe).
  * sync tail: Time kernel spent flushing dirty pages remaining at process exit.
EOF
}

# --- Command Line Parsing ---
while [[ $# -gt 0 ]]; do
    case "$1" in
        --tarball)
            TARBALLS+=("$2"); shift 2 ;;
        --target)
            TARGETS+=("$2"); shift 2 ;;
        --runs)
            RUNS="$2"; shift 2 ;;
        --warmup)
            WARMUP="$2"; shift 2 ;;
        --workers)
            WORKERS="$2"; shift 2 ;;
        --bin)
            DAETAR_BIN="$2"; shift 2 ;;
        --daetar-only)
            DAETAR_ONLY=1; shift ;;
        --archive-cache)
            ARCHIVE_CACHE="$2"; shift 2 ;;
        --verify)
            VERIFY="$2"; shift 2 ;;
        --out)
            OUT_DIR="$2"; shift 2 ;;
        --summarize)
            SUMMARIZE_FILE="$2"; shift 2 ;;
        -y|--yes)
            CONFIRM_YES=1; shift ;;
        --no-drop-caches)
            NO_DROP_CACHES=1; shift ;;
        -h|--help)
            usage; exit 0 ;;
        *)
            log_error "Unknown option: $1"; usage; exit 1 ;;
    esac
done

# If --summarize is requested, run Python helper and exit immediately
if [[ -n "${SUMMARIZE_FILE}" ]]; then
    if [[ ! -f "${SUMMARIZE_FILE}" ]]; then
        log_error "CSV file '${SUMMARIZE_FILE}' not found."
        exit 1
    fi
    python3 "${REPO_ROOT}/tests/perf/bench_summary.py" --csv "${SUMMARIZE_FILE}"
    exit $?
fi

# Full verification compatibility warning
if [[ "${VERIFY}" == "full" && "${DAETAR_ONLY}" -eq 1 ]]; then
    log_warn "NOTICE: Full content verification requires a baseline tool and is skipped with --daetar-only."
fi

# Root Privilege Check
if [[ "${EUID}" -ne 0 && "${NO_DROP_CACHES}" -eq 0 ]]; then
    log_error "This script requires root privileges to drop filesystem caches (echo 3 > /proc/sys/vm/drop_caches)."
    log_info "Please run with sudo: sudo $0 $*"
    log_info "Alternatively, pass --no-drop-caches for testing without root (not recommended for benchmarking)."
    exit 1
fi

if [[ "${NO_DROP_CACHES}" -eq 1 ]]; then
    log_warn "NOTICE: Running with --no-drop-caches. Cache flushing is disabled; cold cache isolation will not be enforced."
fi

# Default Tarballs and Targets if not specified
if [[ ${#TARBALLS[@]} -eq 0 ]]; then
    TARBALLS=("${REPO_ROOT}/tmp/tensorflow-22.05.tar.zst")
fi
if [[ ${#TARGETS[@]} -eq 0 ]]; then
    TARGETS=("${REPO_ROOT}/tmp/daetar-target")
fi

# Validate Binary
if [[ ! -x "${DAETAR_BIN}" ]]; then
    log_error "Daetar release binary not found or not executable at '${DAETAR_BIN}'."
    log_info "Build with: cargo build --release"
    exit 1
fi

# Detect /usr/bin/time
TIME_BIN="/usr/bin/time"
if [[ ! -x "${TIME_BIN}" ]]; then
    TIME_BIN=""
    log_warn "/usr/bin/time not found; user/sys CPU and RSS metrics will not be collected in this environment."
fi

# Detect Per-Filesystem Sync Support (sync -f)
SYNC_CMD="sync"
TEST_SYNC_DIR="$(mktemp -d /tmp/daetar-sync-test.XXXXXX)"
if sync -f "${TEST_SYNC_DIR}" 2>/dev/null; then
    SYNC_CMD="sync -f"
fi
rm -rf "${TEST_SYNC_DIR}"
log_info "Detected filesystem sync mechanism: '${SYNC_CMD}'"

# Validate Tarballs
VALID_TARBALLS=()
for tb in "${TARBALLS[@]}"; do
    if [[ ! -f "${tb}" ]]; then
        log_error "Tarball not found at '${tb}'."
        exit 1
    fi
    VALID_TARBALLS+=("$(cd "$(dirname "${tb}")" && pwd)/$(basename "${tb}")")
done

# Validate Target Directories & Apply Strict Safety Invariants
VALID_TARGETS=()
EXEC_DIRS=()
MARKER_FILE_NAME=".daetar_bench_marker"
SUBDIR_NAME="daetar_bench_run"

for tgt in "${TARGETS[@]}"; do
    mkdir -p "${tgt}"
    tgt_abs="$(cd "${tgt}" && pwd)"

    # Safety Invariant 1: Refuse root or home directories
    if [[ "${tgt_abs}" == "/" || "${tgt_abs}" == "/root" || "${tgt_abs}" == "${HOME}" ]]; then
        log_error "Target directory '${tgt_abs}' is a critical system directory. Refusing to use as benchmark target."
        exit 1
    fi

    # Safety Invariant 2: Refuse repository root or directories containing archives
    if [[ "${tgt_abs}" == "${REPO_ROOT}" || "${tgt_abs}" == "${REPO_ROOT}/"* ]]; then
        # Allow subdirectories inside repo tmp only
        if [[ "${tgt_abs}" != "${REPO_ROOT}/tmp"* ]]; then
            log_error "Target directory '${tgt_abs}' is inside workspace source tree. Refusing to delete repository files."
            exit 1
        fi
    fi
    for tb in "${VALID_TARBALLS[@]}"; do
        tb_dir="$(dirname "${tb}")"
        if [[ "${tgt_abs}" == "${tb_dir}" ]]; then
            log_error "Target directory '${tgt_abs}' is the same directory as tarball '${tb}'. Refusing to risk tarball deletion."
            exit 1
        fi
    done

    marker="${tgt_abs}/${MARKER_FILE_NAME}"
    exec_dir="${tgt_abs}/${SUBDIR_NAME}"

    # Safety Invariant 3: Marker check
    if [[ -f "${marker}" ]]; then
        : # Valid benchmark target previously marked
    else
        # If directory contains existing non-benchmark files, refuse to claim it
        has_other_items=false
        shopt -s nullglob dotglob
        for item in "${tgt_abs}"/*; do
            base_item="$(basename "${item}")"
            if [[ "${base_item}" != "${SUBDIR_NAME}" && "${base_item}" != "${MARKER_FILE_NAME}" ]]; then
                has_other_items=true
                break
            fi
        done
        shopt -u nullglob dotglob

        if [[ "${has_other_items}" == true ]]; then
            log_error "Target directory '${tgt_abs}' is not empty and lacks '${MARKER_FILE_NAME}'."
            log_error "Refusing to overwrite an existing directory without explicit benchmark marker."
            exit 1
        fi
        # Target is empty or newly created; place marker
        touch "${marker}"
        log_info "Created benchmark safety marker at '${marker}'."
    fi

    mkdir -p "${exec_dir}"
    VALID_TARGETS+=("${tgt_abs}")
    EXEC_DIRS+=("${exec_dir}")
done

# Print Safety Confirmation
log_step "Safety & Execution Confirmation"
echo "The following benchmark execution subdirectories will be completely wiped before each run:"
for ed in "${EXEC_DIRS[@]}"; do
    echo -e "  - ${RED}${ed}${NC}"
done
echo ""

if [[ "${CONFIRM_YES}" -eq 0 ]]; then
    read -r -p "Are you sure you want to proceed and wipe the contents of these directories? [y/N] " confirm
    if [[ "${confirm}" != "y" && "${confirm}" != "Y" ]]; then
        echo "Aborted by user."
        exit 0
    fi
fi

# Prepare Output Directory and Results CSV
TIMESTAMP="$(date +%Y%m%d_%H%M%S)"
IS_TEMP_OUT=0
if [[ -z "${OUT_DIR}" ]]; then
    OUT_DIR="$(mktemp -d /tmp/daetar-benchmark-results.XXXXXX)"
    IS_TEMP_OUT=1
else
    mkdir -p "${OUT_DIR}"
fi
LOGS_DIR="${OUT_DIR}/logs"
mkdir -p "${LOGS_DIR}"
RESULTS_CSV="${OUT_DIR}/results.csv"

echo "matrix_id,tarball,tarball_mb,target,target_fs,tool,run_idx,position,archive_cache,ready_sec,sync_sec,durable_sec,sync_tail_pct,user_sec,sys_sec,max_rss_kb,dirty_mb_at_exit,writeback_mb_at_exit,exit_code,manifest_hash" > "${RESULTS_CSV}"

# shellcheck disable=SC2329
cleanup() {
    local exit_code=$?
    if [[ "${IS_TEMP_OUT}" -eq 1 && -d "${OUT_DIR}" ]]; then
        # Preserve CSV in current directory if temp dir was used
        if [[ -f "${RESULTS_CSV}" ]]; then
            cp -f "${RESULTS_CSV}" "./benchmark_results_${TIMESTAMP}.csv" 2>/dev/null || true
            log_info "Copied benchmark results CSV to './benchmark_results_${TIMESTAMP}.csv'."
        fi
        rm -rf "${OUT_DIR}" 2>/dev/null || true
    fi
    exit "${exit_code}"
}
trap cleanup EXIT INT TERM

# Settle helper: wait until kernel dirty + writeback pages settle below 1 MB
settle_writeback() {
    local target_dir="$1"
    local t0
    t0=$(date +%s)
    local timeout=60

    ${SYNC_CMD} "${target_dir}"

    while true; do
        local dirty_kb
        dirty_kb=$(grep '^Dirty:' /proc/meminfo | awk '{print $2}')
        local wb_kb
        wb_kb=$(grep '^Writeback:' /proc/meminfo | awk '{print $2}')
        local sum_kb=$(( ${dirty_kb:-0} + ${wb_kb:-0} ))

        if (( sum_kb < 1024 )); then
            break
        fi

        local elapsed=$(( $(date +%s) - t0 ))
        if (( elapsed >= timeout )); then
            log_warn "Settle timeout reached (${timeout}s) waiting for dirty/writeback memory to clear (remaining: ${sum_kb} kB)."
            break
        fi
        sleep 0.2
    done
}

# Determine tools for an archive
get_tools_for_archive() {
    local tb="$1"
    if [[ "${DAETAR_ONLY}" -eq 1 ]]; then
        echo "daetar"
        return
    fi

    if [[ "${tb}" == *.zst || "${tb}" == *.zstd || "${tb}" == *.gz || "${tb}" == *.tgz || "${tb}" == *.bz2 || "${tb}" == *.xz ]]; then
        echo "gnutar-int gnutar-pipe daetar"
    else
        # Uncompressed tar: gnutar-int and gnutar-pipe are identical
        echo "gnutar-pipe daetar"
    fi
}

# Determine decompression command and tar flag
get_decompress_info() {
    local tb="$1"
    if [[ "${tb}" == *.zst || "${tb}" == *.zstd ]]; then
        echo "zstd -d -c -T0|--zstd"
    elif [[ "${tb}" == *.gz || "${tb}" == *.tgz ]]; then
        echo "gzip -d -c|-z"
    elif [[ "${tb}" == *.bz2 || "${tb}" == *.tbz2 ]]; then
        echo "bzip2 -d -c|-j"
    elif [[ "${tb}" == *.xz || "${tb}" == *.txz ]]; then
        echo "xz -d -c|-J"
    else
        echo "cat|"
    fi
}

# Calculate total runs planned
TOTAL_PLANNED_RUNS=0
PAIRS=()
for tb in "${VALID_TARBALLS[@]}"; do
    tb_name="$(basename "${tb}")"
    for tgt_idx in "${!VALID_TARGETS[@]}"; do
        tgt="${VALID_TARGETS[${tgt_idx}]}"
        tools_str="$(get_tools_for_archive "${tb}")"
        read -r -a tool_list <<< "${tools_str}"
        n_tools=${#tool_list[@]}
        runs_pair=$(( (WARMUP + RUNS) * n_tools ))
        TOTAL_PLANNED_RUNS=$(( TOTAL_PLANNED_RUNS + runs_pair ))
        PAIRS+=("${tb}|${tgt}|${EXEC_DIRS[${tgt_idx}]}")
    done
done

log_step "Benchmark Matrix Overview"
echo "Matrix Plan: ${#PAIRS[@]} (tarball, target) pair(s), ${RUNS} measured run(s) + ${WARMUP} warmup run(s) per tool."
echo "Total executions planned: ${TOTAL_PLANNED_RUNS}"
for pair in "${PAIRS[@]}"; do
    IFS='|' read -r tb tgt ed <<< "${pair}"
    echo "  - Pair: $(basename "${tb}") -> ${tgt} (Subdir: ${ed})"
done
echo ""

WORKERS_ARG=""
if [[ -n "${WORKERS}" ]]; then
    WORKERS_ARG="--workers ${WORKERS}"
fi

ANY_MISMATCH=0
ANY_FAILED_RUN=0
TOTAL_FAILED_RUNS=0
FAILED_RUN_DETAILS=()
declare -A FIRST_MANIFEST_HASH
declare -A FIRST_MANIFEST_TOOL
declare -A TOOL_MANIFEST_RECORDED
declare -A TOOL_RECORDED_HASH

# ==============================================================================
# MAIN BENCHMARK EXECUTION MATRIX
# ==============================================================================

pair_counter=0
for pair in "${PAIRS[@]}"; do
    pair_counter=$(( pair_counter + 1 ))
    IFS='|' read -r tarball target exec_dir <<< "${pair}"
    tb_name="$(basename "${tarball}")"
    tb_size_mb=$(du -m "${tarball}" | cut -f1)
    target_fs=$(stat -f -c %T "${target}" 2>/dev/null || echo "unknown")

    tools_str="$(get_tools_for_archive "${tarball}")"
    read -r -a tools <<< "${tools_str}"
    num_tools=${#tools[@]}

    IFS='|' read -r decompress_cmd tar_decompress_opt <<< "$(get_decompress_info "${tarball}")"

    log_step "Executing Pair ${pair_counter}/${#PAIRS[@]}: ${tb_name} -> ${target} (${target_fs})"
    echo "  Archive: ${tb_name} (${tb_size_mb} MB) | Tools: ${tools[*]} | Cache: ${ARCHIVE_CACHE}"

    TOTAL_ROUNDS=$(( WARMUP + RUNS ))
    for (( round=1; round<=TOTAL_ROUNDS; round++ )); do
        is_warmup=false
        run_label="${round}"
        if (( round <= WARMUP )); then
            is_warmup=true
            run_label="warmup_${round}"
        else
            run_label=$(( round - WARMUP ))
        fi

        # Interleaved position rotation: round r starts at tool index (r - 1) % num_tools
        start_idx=$(( (round - 1) % num_tools ))

        for (( p=0; p<num_tools; p++ )); do
            tool_idx=$(( (start_idx + p) % num_tools ))
            tool="${tools[${tool_idx}]}"

            log_prefix="[Pair ${pair_counter} Round ${round}/${TOTAL_ROUNDS} Pos ${p}] (${tool})"

            # 1. Reset target execution subdirectory
            rm -rf "${exec_dir:?}"/* "${exec_dir:?}"/.[!.]* 2>/dev/null || true
            settle_writeback "${target}"

            # 2. Cold cache flush
            if [[ "${NO_DROP_CACHES}" -eq 0 ]]; then
                echo 3 > /proc/sys/vm/drop_caches
            fi

            # 3. Archive cache policy
            if [[ "${ARCHIVE_CACHE}" == "warm" ]]; then
                cat "${tarball}" > /dev/null
            fi

            time_file="${OUT_DIR}/time_${tool}_${tb_name}_r${round}_p${p}.txt"
            log_file="${LOGS_DIR}/${tool}_${tb_name}_r${round}_p${p}.log"

            # 4. Construct execution command with pipefail enabled
            case "${tool}" in
                gnutar-int)
                    if [[ -n "${tar_decompress_opt}" ]]; then
                        exec_cmd="set -o pipefail; tar -C '${exec_dir}' ${tar_decompress_opt} -xf '${tarball}'"
                    else
                        exec_cmd="set -o pipefail; tar -C '${exec_dir}' -xf '${tarball}'"
                    fi
                    ;;
                gnutar-pipe)
                    if [[ "${decompress_cmd}" == "cat" ]]; then
                        exec_cmd="set -o pipefail; tar -C '${exec_dir}' -xf '${tarball}'"
                    else
                        exec_cmd="set -o pipefail; ${decompress_cmd} '${tarball}' | tar -x -C '${exec_dir}'"
                    fi
                    ;;
                daetar)
                    if [[ "${decompress_cmd}" == "cat" ]]; then
                        exec_cmd="set -o pipefail; '${DAETAR_BIN}' --target '${exec_dir}' --stats ${WORKERS_ARG} < '${tarball}' 2> '${log_file}'"
                    else
                        exec_cmd="set -o pipefail; ${decompress_cmd} '${tarball}' | '${DAETAR_BIN}' --target '${exec_dir}' --stats ${WORKERS_ARG} 2> '${log_file}'"
                    fi
                    ;;
            esac

            # 5. Measure READY Time (Pipeline Start to Process Exit)
            t_ready0="${EPOCHREALTIME}"
            retcode=0
            if [[ -n "${TIME_BIN}" ]]; then
                "${TIME_BIN}" -v -o "${time_file}" bash -c "${exec_cmd}" || retcode=$?
            else
                bash -c "${exec_cmd}" || retcode=$?
                echo "" > "${time_file}"
            fi
            t_ready1="${EPOCHREALTIME}"

            if [[ "${retcode}" -ne 0 ]]; then
                ANY_FAILED_RUN=1
                TOTAL_FAILED_RUNS=$(( TOTAL_FAILED_RUNS + 1 ))
                FAILED_RUN_DETAILS+=("${tool} on ${tb_name} -> ${target} (round ${round}, exit code ${retcode})")
                log_error "  ${log_prefix}: FAILED with non-zero exit code ${retcode}!"
            fi

            # 6. Immediate snapshot of dirty & writeback memory at exit
            dirty_kb=$(grep '^Dirty:' /proc/meminfo | awk '{print $2}')
            wb_kb=$(grep '^Writeback:' /proc/meminfo | awk '{print $2}')
            dirty_mb=$(awk "BEGIN {printf \"%.2f\", ${dirty_kb:-0}/1024}")
            wb_mb=$(awk "BEGIN {printf \"%.2f\", ${wb_kb:-0}/1024}")

            # 7. Measure DURABLE Time (syncfs tail)
            t_sync0="${EPOCHREALTIME}"
            ${SYNC_CMD} "${exec_dir}"
            t_sync1="${EPOCHREALTIME}"

            # Compute timing metrics
            ready_sec=$(awk "BEGIN {printf \"%.6f\", ${t_ready1} - ${t_ready0}}")
            sync_sec=$(awk "BEGIN {printf \"%.6f\", ${t_sync1} - ${t_sync0}}")
            durable_sec=$(awk "BEGIN {printf \"%.6f\", ${ready_sec} + ${sync_sec}}")
            sync_tail_pct=$(awk "BEGIN {if (${durable_sec} > 0) printf \"%.1f\", (${sync_sec} / ${durable_sec}) * 100; else print \"0.0\"}")

            # Parse CPU and RSS
            user_sec=$(grep "User time (seconds):" "${time_file}" 2>/dev/null | awk '{print $NF}' || echo "0.0")
            sys_sec=$(grep "System time (seconds):" "${time_file}" 2>/dev/null | awk '{print $NF}' || echo "0.0")
            max_rss_kb=$(grep "Maximum resident set size (kbytes):" "${time_file}" 2>/dev/null | awk '{print $NF}' || echo "0")

            # 8. Manifest verification (built once per tool per pair on its first successful measured run)
            m_hash=""
            pair_key="${tarball}|${target}"
            tool_key="${pair_key}|${tool}"
            if [[ "${is_warmup}" == false && "${retcode}" -eq 0 ]]; then
                if [[ -z "${TOOL_MANIFEST_RECORDED[${tool_key}]:-}" ]]; then
                    TOOL_MANIFEST_RECORDED["${tool_key}"]="1"
                    m_hash=$(cd "${exec_dir}" && find . -mindepth 1 -printf '%P\t%y\t%s\t%m\t%U\t%G\t%T@\t%l\n' 2>/dev/null | \
                        LC_ALL=C awk -F'\t' 'BEGIN {OFS="\t"} $2=="d" {$3=0; $7=0} $2=="l" {$7=0} {$7=int($7); print}' | \
                        LC_ALL=C sort | sha256sum | awk '{print $1}')
                    TOOL_RECORDED_HASH["${tool_key}"]="${m_hash}"

                    files_cnt=$(cd "${exec_dir}" && find . -mindepth 1 -type f 2>/dev/null | wc -l)
                    dirs_cnt=$(cd "${exec_dir}" && find . -mindepth 1 -type d 2>/dev/null | wc -l)
                    syms_cnt=$(cd "${exec_dir}" && find . -mindepth 1 -type l 2>/dev/null | wc -l)

                    if [[ -z "${FIRST_MANIFEST_HASH[${pair_key}]:-}" ]]; then
                        FIRST_MANIFEST_HASH["${pair_key}"]="${m_hash}"
                        FIRST_MANIFEST_TOOL["${pair_key}"]="${tool}"
                        log_info "  Manifest recorded for pair from successful '${tool}' run (${files_cnt} files, ${dirs_cnt} dirs, ${syms_cnt} symlinks): sha256=${m_hash:0:16}..."
                    else
                        expected_hash="${FIRST_MANIFEST_HASH[${pair_key}]}"
                        if [[ "${m_hash}" != "${expected_hash}" ]]; then
                            ANY_MISMATCH=1
                            log_error "  [MANIFEST MISMATCH] Tool '${tool}' produced manifest ${m_hash:0:16}..., expected ${expected_hash:0:16}... (established by '${FIRST_MANIFEST_TOOL[${pair_key}]}')"
                        else
                            log_success "  Manifest verified for '${tool}': sha256 matches ${m_hash:0:16}..."
                        fi
                    fi
                else
                    m_hash="${TOOL_RECORDED_HASH[${tool_key}]}"
                fi
            fi

            tag=""
            if [[ "${is_warmup}" == true ]]; then tag=" [WARMUP]"; fi
            echo "  ${log_prefix}${tag}: ready=${ready_sec}s sync_tail=${sync_sec}s (${sync_tail_pct}%) durable=${durable_sec}s dirty@exit=${dirty_mb}MB"

            # Append to CSV for measured runs
            if [[ "${is_warmup}" == false ]]; then
                echo "${TIMESTAMP},${tarball},${tb_size_mb},${target},${target_fs},${tool},${run_label},${p},${ARCHIVE_CACHE},${ready_sec},${sync_sec},${durable_sec},${sync_tail_pct},${user_sec:-0.0},${sys_sec:-0.0},${max_rss_kb:-0},${dirty_mb},${wb_mb},${retcode},${m_hash}" >> "${RESULTS_CSV}"
            fi
        done
    done

    # Check that at least one run of the pair succeeded
    pair_key="${tarball}|${target}"
    if [[ -z "${FIRST_MANIFEST_HASH[${pair_key}]:-}" ]]; then
        log_error "  [ERROR] No successful run for pair ${tb_name} -> ${target}; cannot establish verification manifest."
        ANY_FAILED_RUN=1
        TOTAL_FAILED_RUNS=$(( TOTAL_FAILED_RUNS + 1 ))
    fi

    # Full verification pass if requested (--verify full)
    if [[ "${VERIFY}" == "full" && "${DAETAR_ONLY}" -eq 0 ]]; then
        log_step "Running Full Content Verification (sha256sum over all regular files)"
        declare -A TOOL_CONTENT_DIGEST
        for tool in "${tools[@]}"; do
            rm -rf "${exec_dir:?}"/* "${exec_dir:?}"/.[!.]* 2>/dev/null || true
            settle_writeback "${target}"
            case "${tool}" in
                gnutar-int)
                    if [[ -n "${tar_decompress_opt}" ]]; then
                        bash -c "set -o pipefail; tar -C '${exec_dir}' ${tar_decompress_opt} -xf '${tarball}'"
                    else
                        bash -c "set -o pipefail; tar -C '${exec_dir}' -xf '${tarball}'"
                    fi
                    ;;
                gnutar-pipe)
                    if [[ "${decompress_cmd}" == "cat" ]]; then
                        bash -c "set -o pipefail; tar -C '${exec_dir}' -xf '${tarball}'"
                    else
                        bash -c "set -o pipefail; ${decompress_cmd} '${tarball}' | tar -x -C '${exec_dir}'"
                    fi
                    ;;
                daetar)
                    if [[ "${decompress_cmd}" == "cat" ]]; then
                        bash -c "set -o pipefail; '${DAETAR_BIN}' --target '${exec_dir}' ${WORKERS_ARG} < '${tarball}' 2>/dev/null"
                    else
                        bash -c "set -o pipefail; ${decompress_cmd} '${tarball}' | '${DAETAR_BIN}' --target '${exec_dir}' ${WORKERS_ARG} 2>/dev/null"
                    fi
                    ;;
            esac
            TOOL_CONTENT_DIGEST["${tool}"]=$(cd "${exec_dir}" && find . -type f -exec sha256sum {} + 2>/dev/null | LC_ALL=C sort | sha256sum | awk '{print $1}')
            echo "  Tool '${tool}' content sha256: ${TOOL_CONTENT_DIGEST[${tool}]:0:16}..."
        done

        base_digest="${TOOL_CONTENT_DIGEST[${tools[0]}]}"
        for tool in "${tools[@]}"; do
            if [[ "${TOOL_CONTENT_DIGEST[${tool}]}" != "${base_digest}" ]]; then
                ANY_MISMATCH=1
                log_error "Full content verification MISMATCH between tools! '${tool}' differed."
            fi
        done
    fi
done

# ==============================================================================
# REPORTING & STATISTICAL SUMMARY
# ==============================================================================

log_step "Generating Final Benchmark Summary"
python3 "${REPO_ROOT}/tests/perf/bench_summary.py" --csv "${RESULTS_CSV}"

if [[ "${VERIFY}" == "full" && "${DAETAR_ONLY}" -eq 1 ]]; then
    log_warn "NOTICE: Full content verification was skipped because --daetar-only was specified."
fi

if [[ "${TOTAL_FAILED_RUNS}" -gt 0 ]]; then
    echo ""
    log_error "Failed Runs Summary (${TOTAL_FAILED_RUNS} failed execution(s) recorded):"
    for detail in "${FAILED_RUN_DETAILS[@]}"; do
        log_error "  - ${detail}"
    done
fi

if [[ "${ANY_MISMATCH}" -ne 0 ]]; then
    log_error "Extraction verification failed: manifest mismatch detected across tool outputs!"
    exit 2
fi

if [[ "${ANY_FAILED_RUN}" -ne 0 || "${TOTAL_FAILED_RUNS}" -gt 0 ]]; then
    log_error "Benchmark run encountered ${TOTAL_FAILED_RUNS} tool failure(s). Exiting with error."
    exit 3
fi

log_success "Deployment benchmark matrix completed successfully."
exit 0
