#!/usr/bin/env bash
set -euo pipefail

# Performance Validation Matrix Runner for Daetar
# Interleaves execution across multiple configurations and binaries with position rotation,
# settle stabilization, pre-flight archive throughput testing, and safety guards.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
DEFAULT_BIN="${REPO_ROOT}/target/release/daetar"
PERF_DIR="${REPO_ROOT}/tmp/perf"

CONFIG_SPECS=()
WORKLOADS=("W1")
RUNS=7
WARMUP=1
SETTLE_SEC=2
ROTATE=true
TARGET_ROOT="/tmp/daetar_perf_target"
COLD=false
WORKERS=""
SCALE=1.0

print_help() {
    cat <<EOF
Usage: $0 [OPTIONS]

Options:
    --config NAME=BINARY[:EXP] Repeatable configuration spec (e.g. --config prejail=/path/daetar-prejail --config head=target/release/daetar)
                               Short names supported as shortcuts for default binary: default, io_uring_off, fanout_2, large_double, reader_ensure_parent_off
    --workloads "W1 W2 ..."    Space-separated workload names (default: W1)
    --runs N                   Number of measured interleaved runs per config (default: 7)
    --warmup N                 Number of unmeasured warm-up rounds per config (default: 1)
    --settle-sec N             Additional stabilization sleep after writeback clears (default: 2)
    --no-rotate                Disable round-robin position rotation across rounds
    --target-root PATH         Target extraction root directory (default: /tmp/daetar_perf_target)
    --perf-dir PATH            Directory for workloads and results (default: ./tmp/perf)
    --cold                     Drop page caches before each run (requires root, aborts otherwise)
    --workers N                Override worker count for all configurations
    --scale FLOAT              Scale factor for workload generator (default: 1.0)
    --bin PATH                 Override default daetar release binary path
    -h, --help                 Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --config)
            CONFIG_SPECS+=("$2"); shift 2 ;;
        --configs)
            # Legacy space-separated shortcuts
            for c in $2; do CONFIG_SPECS+=("$c"); done; shift 2 ;;
        --workloads)
            read -r -a WORKLOADS <<< "$2"; shift 2 ;;
        --runs)
            RUNS="$2"; shift 2 ;;
        --warmup)
            WARMUP="$2"; shift 2 ;;
        --settle-sec)
            SETTLE_SEC="$2"; shift 2 ;;
        --no-rotate)
            ROTATE=false; shift 1 ;;
        --target-root)
            TARGET_ROOT="$2"; shift 2 ;;
        --perf-dir)
            PERF_DIR="$2"; shift 2 ;;
        --cold)
            COLD=true; shift 1 ;;
        --workers)
            WORKERS="$2"; shift 2 ;;
        --scale)
            SCALE="$2"; shift 2 ;;
        --bin)
            DEFAULT_BIN="$2"; shift 2 ;;
        -h|--help)
            print_help; exit 0 ;;
        *)
            echo "Unknown option: $1" >&2; print_help; exit 1 ;;
    esac
done

# If no configs specified, default to baseline shortcut
if [[ ${#CONFIG_SPECS[@]} -eq 0 ]]; then
    CONFIG_SPECS=("default" "io_uring_off" "fanout_2" "large_double" "reader_ensure_parent_off")
fi

# If --cold specified, verify root privileges immediately
if [[ "${COLD}" == true ]] && [[ "${EUID}" -ne 0 ]]; then
    echo "ERROR: --cold was specified but script is not running as root. Aborting." >&2
    exit 1
fi

TIMESTAMP="$(date +%Y%m%d_%H%M%S)"
WORKLOADS_DIR="${PERF_DIR}/workloads"
RESULTS_DIR="${PERF_DIR}/results/${TIMESTAMP}"
mkdir -p "${WORKLOADS_DIR}" "${RESULTS_DIR}"

# Parse and normalize configuration specs
CONFIGS_PARSED=()
declare -A BIN_COMMITS
declare -A BIN_SUPPORTS_STATS
declare -A BIN_SUPPORTS_WORKERS
declare -A BIN_VERSIONS

for spec in "${CONFIG_SPECS[@]}"; do
    if [[ "${spec}" =~ ^([^=]+)=([^:]+)(:(.*))?$ ]]; then
        cfg_name="${BASH_REMATCH[1]}"
        cfg_bin="${BASH_REMATCH[2]}"
        cfg_exp="${BASH_REMATCH[4]:-}"
    else
        cfg_name="${spec}"
        cfg_bin="${DEFAULT_BIN}"
        case "${spec}" in
            default)                  cfg_exp="" ;;
            io_uring_off)             cfg_exp="io_uring=off" ;;
            fanout_2)                 cfg_exp="fanout=2" ;;
            fanout_4)                 cfg_exp="fanout=4" ;;
            fanout_all)               cfg_exp="fanout=all" ;;
            large_sync)               cfg_exp="large=sync" ;;
            large_no_fadvise)         cfg_exp="large=no-fadvise" ;;
            large_sync_range)         cfg_exp="large=sync-range" ;;
            large_double)             cfg_exp="large=double" ;;
            reader_ensure_parent_off) cfg_exp="reader_ensure_parent=off" ;;
            *)                        cfg_exp="${spec}" ;;
        esac
    fi

    if [[ ! -x "${cfg_bin}" ]]; then
        echo "ERROR: Binary '${cfg_bin}' for config '${cfg_name}' does not exist or is not executable." >&2
        exit 1
    fi

    CONFIGS_PARSED+=("${cfg_name}|${cfg_bin}|${cfg_exp}")

    # Probe binary capabilities and commit
    if [[ -z "${BIN_COMMITS[${cfg_bin}]:-}" ]]; then
        help_text="$("${cfg_bin}" --help 2>&1 || true)"
        if [[ "${help_text}" == *"--stats"* ]]; then
            BIN_SUPPORTS_STATS["${cfg_bin}"]="true"
        else
            BIN_SUPPORTS_STATS["${cfg_bin}"]="false"
        fi

        if [[ "${help_text}" == *"--workers"* ]]; then
            BIN_SUPPORTS_WORKERS["${cfg_bin}"]="true"
        else
            BIN_SUPPORTS_WORKERS["${cfg_bin}"]="false"
        fi

        bin_dir="$(dirname "${cfg_bin}")"
        commit="$(git -C "${bin_dir}" rev-parse --short HEAD 2>/dev/null || echo "unknown")"
        version="$("${cfg_bin}" --version 2>&1 | head -n1 || echo "unknown")"
        BIN_COMMITS["${cfg_bin}"]="${commit}"
        BIN_VERSIONS["${cfg_bin}"]="${version}"
    fi
done

NUM_CONFIGS=${#CONFIGS_PARSED[@]}

# Pre-flight generation & sequential read throughput test
declare -A ARCHIVE_MB_S
max_workload_bytes=0

for wl in "${WORKLOADS[@]}"; do
    tarball="${WORKLOADS_DIR}/${wl}_scale_${SCALE}.tar"
    expected="${tarball}.expected"
    if [[ ! -f "${tarball}" ]] || [[ ! -f "${expected}" ]]; then
        python3 "${SCRIPT_DIR}/gen_workloads.py" generate --workload "${wl}" --scale "${SCALE}" --output "${tarball}"
    fi

    if [[ -f "${expected}" ]]; then
        wl_bytes=$(python3 -c "import json; print(json.load(open('${expected}'))['total_extracted_bytes'])")
        if (( wl_bytes > max_workload_bytes )); then
            max_workload_bytes=${wl_bytes}
        fi
    fi

    # Measure sequential read speed
    if [[ "${COLD}" == true ]]; then
        sync
        echo 3 > /proc/sys/vm/drop_caches
    fi

    read_speed=$(python3 -I -c "
import time, os
t0 = time.perf_counter()
with open('${tarball}', 'rb') as fp:
    while fp.read(1024*1024):
        pass
t1 = time.perf_counter()
dur = t1 - t0
sz_mb = os.path.getsize('${tarball}') / (1024*1024)
print(f'{(sz_mb / dur):.1f}' if dur > 0 else '0.0')
")
    ARCHIVE_MB_S["${wl}"]="${read_speed}"

    speed_num=$(python3 -c "print(float('${read_speed}'))")
    if (( $(python3 -c "print(1 if ${speed_num} < 1500.0 else 0)") )); then
        echo "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!" >&2
        echo "WARNING: Archive source is slower than expected (${read_speed} MB/s < 1500 MB/s) on ${wl}!" >&2
        echo "Results will be input-bound. Put --perf-dir on tmpfs (/dev/shm) or a faster disk." >&2
        echo "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!" >&2
    fi
done

# Safety: Dedicated sub-directory and marker guard inside TARGET_ROOT
EXEC_TARGET="${TARGET_ROOT}/daetar_perf_run"
mkdir -p "${TARGET_ROOT}"
touch "${TARGET_ROOT}/.daetar_perf_target"

safe_clean_target() {
    local dir="$1"
    if [[ ! -f "${TARGET_ROOT}/.daetar_perf_target" ]]; then
        echo "ERROR: Safety check failed! Marker '${TARGET_ROOT}/.daetar_perf_target' not found. Refusing to delete!" >&2
        exit 1
    fi
    rm -rf "${dir}"
    mkdir -p "${dir}"
}

# Free space pre-flight check (require at least 2x max extracted size)
target_free_bytes=$(python3 -c "import os; st = os.statvfs('${TARGET_ROOT}'); print(st.f_bavail * st.f_frsize)")
required_free_bytes=$(( max_workload_bytes * 2 ))

if (( target_free_bytes < required_free_bytes )); then
    echo "ERROR: Insufficient free space on filesystem for '${TARGET_ROOT}'." >&2
    echo "  Required (2x extracted): $(( required_free_bytes / (1024*1024) )) MB" >&2
    echo "  Available:               $(( target_free_bytes / (1024*1024) )) MB" >&2
    exit 1
fi

# Detect storage device and filesystem metadata
target_fstype="$(findmnt -T "${TARGET_ROOT}" -o FSTYPE -n 2>/dev/null || stat -f -c %T "${TARGET_ROOT}" 2>/dev/null || echo "Unknown")"
target_options="$(findmnt -T "${TARGET_ROOT}" -o OPTIONS -n 2>/dev/null || echo "Unknown")"
target_source="$(findmnt -T "${TARGET_ROOT}" -o SOURCE -n 2>/dev/null || echo "Unknown")"

archive_fstype="$(findmnt -T "${WORKLOADS_DIR}" -o FSTYPE -n 2>/dev/null || stat -f -c %T "${WORKLOADS_DIR}" 2>/dev/null || echo "Unknown")"
archive_source="$(findmnt -T "${WORKLOADS_DIR}" -o SOURCE -n 2>/dev/null || echo "Unknown")"

# Check device conflicts
if [[ -n "${target_source}" ]] && [[ -n "${archive_source}" ]] && [[ "${target_source}" == "${archive_source}" ]] && [[ "${target_fstype}" != "tmpfs" ]]; then
    echo "WARNING: --perf-dir and --target-root reside on the same block device (${target_source})!" >&2
    echo "Cold archive reads will directly compete with target writes." >&2
fi

rotational="unknown"
if [[ -n "${target_source}" ]] && [[ "${target_source}" =~ /dev/([a-z0-9]+) ]]; then
    dev_name="${BASH_REMATCH[1]}"
    base_dev="$(echo "${dev_name}" | sed -E 's/p?[0-9]+$//')"
    if [[ -f "/sys/block/${base_dev}/queue/rotational" ]]; then
        rotational="$(cat "/sys/block/${base_dev}/queue/rotational")"
    fi
fi

# Record Environment Info
ENV_FILE="${RESULTS_DIR}/environment.txt"
{
    echo "=== Environment Information ==="
    echo "Date:              $(date -u)"
    echo "Kernel:            $(uname -sr)"
    echo "Architecture:      $(uname -m)"
    echo "CPU Model:         $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | xargs || echo 'Unknown')"
    echo "CPU Cores:         $(nproc)"
    echo "Total RAM:         $(grep MemTotal /proc/meminfo | awk '{print $2, $3}')"
    echo "Target Directory:  ${TARGET_ROOT}"
    echo "Target Execution:  ${EXEC_TARGET}"
    echo "Target Source:     ${target_source}"
    echo "Target Filesystem: ${target_fstype}"
    echo "Target Options:    ${target_options}"
    echo "Archive Source:    ${archive_source} (${archive_fstype})"
    echo "Rotational Disk:   ${rotational} (0=SSD/NVMe, 1=HDD)"
    echo "Cold Cache Policy: ${COLD}"
    echo "Position Rotate:   ${ROTATE}"
    echo "Warmup Rounds:     ${WARMUP}"
    echo "Settle Sleep:      ${SETTLE_SEC}s"
    echo ""
    echo "=== Workload Read Throughput ==="
    for wl in "${WORKLOADS[@]}"; do
        echo "Workload [${wl}]: sequential read speed = ${ARCHIVE_MB_S[${wl}]} MB/s"
    done
    echo ""
    echo "=== Configured Binaries ==="
    for item in "${CONFIGS_PARSED[@]}"; do
        IFS='|' read -r c_name c_bin c_exp <<< "${item}"
        echo "Config [${c_name}]:"
        echo "  Binary:     ${c_bin}"
        echo "  Commit:     ${BIN_COMMITS[${c_bin}]}"
        echo "  Version:    ${BIN_VERSIONS[${c_bin}]}"
        echo "  Experiment: ${c_exp:-none}"
    done
    echo "==============================="
} > "${ENV_FILE}"

echo "Recorded environment metadata to ${ENV_FILE}"

CSV_FILE="${RESULTS_DIR}/results.csv"
echo "config,config_desc,commit,workload,scale,workers,position,warmup,run_idx,exit_code,wall_sec,user_sec,sys_sec,max_rss_kb,sync_sec,imbalance,io_uring_writes,posix_writes,ordering_syncs,storage_wait_ms,input_wait_ms,input_share,settle_sec,settle_timeout,archive_mb_s,archive_fs,target_fs,matrix_id,verified" > "${CSV_FILE}"

failed_runs_count=0
TOTAL_ROUNDS=$(( WARMUP + RUNS ))

echo "Starting benchmark matrix: ${NUM_CONFIGS} configs, ${#WORKLOADS[@]} workloads, ${RUNS} measured runs (${WARMUP} warmup rounds)"

# Interleaved Execution Loop
for (( round=1; round<=TOTAL_ROUNDS; round++ )); do
    is_warmup=false
    if (( round <= WARMUP )); then
        is_warmup=true
        run_label="warmup_${round}"
        echo "=== Round ${round}/${TOTAL_ROUNDS} [WARMUP] ==="
    else
        measured_idx=$(( round - WARMUP ))
        run_label="${measured_idx}"
        echo "=== Round ${round}/${TOTAL_ROUNDS} [Run ${measured_idx}/${RUNS}] ==="
    fi

    for wl in "${WORKLOADS[@]}"; do
        tarball="${WORKLOADS_DIR}/${wl}_scale_${SCALE}.tar"
        expected="${tarball}.expected"
        archive_speed="${ARCHIVE_MB_S[${wl}]}"

        # Position rotation: round r starts at index (r-1) mod n
        start_idx=$(( (round - 1) % NUM_CONFIGS ))

        for (( p=0; p<NUM_CONFIGS; p++ )); do
            if [[ "${ROTATE}" == true ]]; then
                idx=$(( (start_idx + p) % NUM_CONFIGS ))
            else
                idx=${p}
            fi

            item="${CONFIGS_PARSED[${idx}]}"
            IFS='|' read -r c_name c_bin c_exp <<< "${item}"

            log_file="${RESULTS_DIR}/${c_name}_${wl}_round${round}_pos${p}.log"
            mem_sample_csv="${RESULTS_DIR}/${c_name}_${wl}_round${round}_pos${p}_mem.csv"

            # 1. Clean execution target directory safely
            safe_clean_target "${EXEC_TARGET}"

            # 2. Settle stabilization between runs (sync + wait for writeback to clear)
            settle_timeout=false
            t_settle_start=$(date +%s%N)
            sync

            # Poll until Dirty and Writeback are below 4MB (4096 kB), max 120s timeout
            poll_start=$(date +%s)
            while true; do
                dirty=$(grep -m1 '^Dirty:' /proc/meminfo | awk '{print $2}' || echo "0")
                writeback=$(grep -m1 '^Writeback:' /proc/meminfo | awk '{print $2}' || echo "0")
                if (( dirty < 4096 )) && (( writeback < 4096 )); then
                    break
                fi
                now=$(date +%s)
                if (( now - poll_start >= 120 )); then
                    settle_timeout=true
                    echo "  WARNING: Settle timed out after 120s (Dirty: ${dirty} kB, Writeback: ${writeback} kB)" >&2
                    break
                fi
                sleep 0.1 2>/dev/null || sleep 1
            done

            if (( SETTLE_SEC > 0 )); then
                sleep "${SETTLE_SEC}"
            fi
            t_settle_end=$(date +%s%N)
            settle_dur=$(python3 -c "print(f'{((${t_settle_end} - ${t_settle_start}) / 1e9):.3f}')")

            # 3. Drop caches if --cold is requested
            if [[ "${COLD}" == true ]]; then
                sync
                echo 3 > /proc/sys/vm/drop_caches
            fi

            # Assemble CLI arguments
            extra_args=()
            if [[ "${BIN_SUPPORTS_STATS[${c_bin}]}" == "true" ]]; then
                extra_args+=("--stats")
            fi
            if [[ -n "${WORKERS}" ]] && [[ "${BIN_SUPPORTS_WORKERS[${c_bin}]}" == "true" ]]; then
                extra_args+=("--workers" "${WORKERS}")
            fi
            if [[ -n "${c_exp}" ]]; then
                extra_args+=("--experiment" "${c_exp}")
            fi

            # Start background memory sampler using setsid for clean process group kill
            echo "timestamp_ms,dirty_kb,writeback_kb" > "${mem_sample_csv}"
            sampler_script="
import os, time, sys
t0 = time.time()
with open(sys.argv[1], 'w') as f:
    f.write('timestamp_ms,dirty_kb,writeback_kb\n')
    while True:
        d = wb = 0
        with open('/proc/meminfo') as m:
            for line in m:
                if line.startswith('Dirty:'): d = line.split()[1]
                elif line.startswith('Writeback:'): wb = line.split()[1]
        elapsed_ms = int((time.time() - t0) * 1000)
        f.write(f'{elapsed_ms},{d},{wb}\n')
        f.flush()
        time.sleep(0.1)
"
            setsid python3 -I -c "${sampler_script}" "${mem_sample_csv}" &
            sampler_pid=$!

            # Execute run via Python helper (safe quoting, no pipes)
            run_output="$(python3 "${SCRIPT_DIR}/runner_helper.py" \
                --bin "${c_bin}" \
                --tarball "${tarball}" \
                --target "${EXEC_TARGET}" \
                --log "${log_file}" \
                "${extra_args[@]}")"

            # Cleanly stop sampler process group
            kill -TERM -- "-${sampler_pid}" 2>/dev/null || kill -TERM "${sampler_pid}" 2>/dev/null || true
            wait "${sampler_pid}" 2>/dev/null || true

            IFS=',' read -r retcode wall user sys_t rss sync_t imb uring posix syncs stor_wait in_wait in_share <<< "${run_output}"

            # Verify extracted tree against generator's expected digest
            verified="true"
            if [[ -f "${expected}" ]]; then
                if ! python3 "${SCRIPT_DIR}/gen_workloads.py" verify --dir "${EXEC_TARGET}" --expected "${expected}" >/dev/null 2>&1; then
                    verified="false"
                    if [[ "${is_warmup}" == false ]]; then
                        failed_runs_count=$(( failed_runs_count + 1 ))
                    fi
                    echo "  [LOUD ERROR] Round ${round} config '${c_name}' on '${wl}' FAILED tree verification!" >&2
                fi
            fi

            if [[ "${retcode}" -ne 0 ]]; then
                verified="false"
                if [[ "${is_warmup}" == false ]]; then
                    failed_runs_count=$(( failed_runs_count + 1 ))
                fi
                echo "  [LOUD ERROR] Round ${round} config '${c_name}' on '${wl}' exited with non-zero code ${retcode}!" >&2
            fi

            c_commit="${BIN_COMMITS[${c_bin}]}"
            workers_val="${WORKERS:-auto}"

            # Write full record to CSV
            echo "${c_name},${c_exp:-default},${c_commit},${wl},${SCALE},${workers_val},${p},${is_warmup},${run_label},${retcode},${wall},${user},${sys_t},${rss},${sync_t},${imb},${uring},${posix},${syncs},${stor_wait},${in_wait},${in_share},${settle_dur},${settle_timeout},${archive_speed},${archive_fstype},${target_fstype},${TIMESTAMP},${verified}" >> "${CSV_FILE}"

            tag=""
            if [[ "${is_warmup}" == true ]]; then tag=" [WARMUP]"; fi
            echo "  [${c_name} on ${wl} pos ${p}${tag}] wall=${wall}s user=${user}s sys=${sys_t}s durable=${sync_t}s in_share=${in_share:-N/A} verified=${verified}"

            # Cleanup execution target
            safe_clean_target "${EXEC_TARGET}"
        done
    done
done

echo ""
echo "Benchmark completed."
echo "Results CSV saved to: ${CSV_FILE}"
echo ""

python3 "${SCRIPT_DIR}/summarize.py" --dir "${RESULTS_DIR}"

if (( failed_runs_count > 0 )); then
    echo "ERROR: ${failed_runs_count} runs encountered failures or verification mismatches!" >&2
    exit 1
fi
