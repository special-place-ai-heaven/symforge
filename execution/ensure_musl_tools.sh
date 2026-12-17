#!/bin/bash
# Supply musl-gcc for the embed-musl job. Prefer the distro package when the
# runner allows package installation; otherwise build the pinned musl 1.2.6
# compiler from official source.
#
# Default source order for the same upstream release tarball (all must match
# the pinned SHA-256 below; verification is never loosened):
#   1. Debian official source pool archive:
#      https://deb.debian.org/debian/pool/main/m/musl/musl_1.2.6.orig.tar.gz
#   2. Alpine Linux distfiles archive:
#      https://distfiles.alpinelinux.org/distfiles/edge/musl-1.2.6.tar.gz
#   3. Buildroot source archive:
#      https://sources.buildroot.net/musl/musl-1.2.6.tar.gz
#   4. musl.libc.org release archive (kept as last fallback while unreliable):
#      https://musl.libc.org/releases/musl-1.2.6.tar.gz
#
# Verified tarballs are cached by version+hash in MUSL_CACHE_DIR (default
# ${XDG_CACHE_HOME:-$HOME/.cache}/symforge/musl). A valid cache hit uses zero
# network; a damaged cache entry is rejected, removed, and repaired. Downloads
# retry a bounded number of times, with per-attempt timeout, a bounded total
# download budget, and per-attempt SHA-256 verification before extraction or
# atomic cache write.
set -euo pipefail
if command -v musl-gcc >/dev/null 2>&1; then
  exit 0
fi
if command -v apt-get >/dev/null 2>&1; then
  as_root=()
  if [ "$(id -u)" -ne 0 ]; then as_root=(sudo -n); fi
  if "${as_root[@]}" true >/dev/null 2>&1; then
    if "${as_root[@]}" apt-get -o Acquire::Retries=3 update -qq >&2 && \
       "${as_root[@]}" apt-get -o Acquire::Retries=3 install -y -qq --no-install-recommends musl-tools >&2; then
      if command -v musl-gcc >/dev/null 2>&1; then
        exit 0
      fi
      echo "ensure_musl_tools: musl-tools installed but musl-gcc is not on PATH; using pinned source fallback" >&2
    else
      echo "ensure_musl_tools: distro musl-tools install failed; using pinned source fallback" >&2
    fi
  fi
fi
prefix="${HOME}/.local/musl-native"
if [ ! -x "${prefix}/bin/musl-gcc" ]; then
  version="1.2.6"
  sha256="${MUSL_TARBALL_SHA256:-d585fd3b613c66151fc3249e8ed44f77020cb5e6c1e635a616d3f9f82460512a}"
  cache_dir="${MUSL_CACHE_DIR:-${XDG_CACHE_HOME:-${HOME}/.cache}/symforge/musl}"
  cache_file="${cache_dir}/musl-${version}.tar.gz"
  attempts="${MUSL_DOWNLOAD_ATTEMPTS:-5}"
  retry_delay="${MUSL_RETRY_DELAY:-2}"
  attempt_timeout="${MUSL_ATTEMPT_TIMEOUT_SECS:-45}"
  total_timeout="${MUSL_DOWNLOAD_TOTAL_TIMEOUT_SECS:-480}"
  if ! [[ "${attempts}" =~ ^[1-9][0-9]*$ ]]; then
    echo "::error::ensure_musl_tools: MUSL_DOWNLOAD_ATTEMPTS must be a positive integer (got '${attempts}')" >&2
    exit 1
  fi
  if ! [[ "${retry_delay}" =~ ^[0-9]+$ ]]; then
    echo "::error::ensure_musl_tools: MUSL_RETRY_DELAY must be a non-negative integer (got '${retry_delay}')" >&2
    exit 1
  fi
  if ! [[ "${attempt_timeout}" =~ ^[1-9][0-9]*$ ]]; then
    echo "::error::ensure_musl_tools: MUSL_ATTEMPT_TIMEOUT_SECS must be a positive integer (got '${attempt_timeout}')" >&2
    exit 1
  fi
  if ! [[ "${total_timeout}" =~ ^[1-9][0-9]*$ ]]; then
    echo "::error::ensure_musl_tools: MUSL_DOWNLOAD_TOTAL_TIMEOUT_SECS must be a positive integer (got '${total_timeout}')" >&2
    exit 1
  fi
  file_sha256() {
    # Read via stdin so sha256sum never escapes a Windows-style filename into
    # the hash column (a leading backslash would otherwise corrupt comparison).
    sha256sum < "$1" 2>/dev/null | awk '{print $1}' || true
  }
  sha256_matches() {
    local file="$1" expected="$2" actual
    actual="$(file_sha256 "${file}")"
    [ "${actual}" = "${expected}" ]
  }
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  tarball=""
  last_error="download failed"

  # Verified cache first: valid -> zero network; damaged -> warn/reject and
  # fall through to the bounded download path (which repairs the cache).
  if [ -f "${cache_file}" ]; then
    if sha256_matches "${cache_file}" "${sha256}"; then
      echo "ensure_musl_tools: cache hit: using verified ${cache_file} (sha256 ${sha256}); no download needed" >&2
      tarball="${cache_file}"
    else
      actual="$(file_sha256 "${cache_file}")"
      echo "ensure_musl_tools: warning: cached tarball ${cache_file} failed SHA-256 verification (expected ${sha256}, got ${actual:-unreadable}); rejecting and removing it" >&2
      rm -f "${cache_file}" 2>/dev/null || true
    fi
  fi

  if [ -z "${tarball}" ]; then
    # Source order/trust: default Debian official source pool, Alpine distfiles,
    # Buildroot sources, then musl.libc.org as last fallback; all are the same
    # upstream release with the same pinned SHA-256. Test overrides:
    # MUSL_TARBALL_URLS is an explicit source list; or MUSL_TARBALL_URL (single
    # offline fixture URL) with optional MUSL_TARBALL_FALLBACK_URL.
    urls=()
    if [ -n "${MUSL_TARBALL_URLS:-}" ]; then
      normalized_urls="${MUSL_TARBALL_URLS//,/ }"
      read -r -a raw_urls <<< "${normalized_urls}"
      for item in "${raw_urls[@]}"; do
        [ -n "${item}" ] && urls+=("${item}")
      done
    elif [ -n "${MUSL_TARBALL_URL:-}" ]; then
      urls+=("${MUSL_TARBALL_URL}")
      if [ -n "${MUSL_TARBALL_FALLBACK_URL:-}" ]; then
        urls+=("${MUSL_TARBALL_FALLBACK_URL}")
      fi
    else
      urls+=("https://deb.debian.org/debian/pool/main/m/musl/musl_${version}.orig.tar.gz")
      urls+=("https://distfiles.alpinelinux.org/distfiles/edge/musl-${version}.tar.gz")
      urls+=("https://sources.buildroot.net/musl/musl-${version}.tar.gz")
      urls+=("https://musl.libc.org/releases/musl-${version}.tar.gz")
    fi
    source_count=${#urls[@]}
    if (( source_count == 0 )); then
      echo "::error::ensure_musl_tools: MUSL_TARBALL_URLS did not contain a usable download URL" >&2
      exit 1
    fi
    downloaded=0
    deadline_exceeded=0
    deadline=$((SECONDS + total_timeout))
    for ((attempt = 1; attempt <= attempts; attempt++)); do
      for ((idx = 0; idx < source_count; idx++)); do
        url="${urls[$idx]}"
        remaining=$((deadline - SECONDS))
        if (( remaining <= 0 )); then
          deadline_exceeded=1
          last_error="total download budget of ${total_timeout}s exceeded"
          break 2
        fi
        max_time="${attempt_timeout}"
        if (( max_time > remaining )); then max_time="${remaining}"; fi
        connect_timeout=15
        if (( max_time < connect_timeout )); then connect_timeout="${max_time}"; fi
        if (( connect_timeout < 1 )); then connect_timeout=1; fi
        echo "ensure_musl_tools: trying source $((idx + 1))/${source_count}: ${url} (trusted official musl source; pinned sha256 ${sha256})" >&2
        rm -f "${tmp}/musl.tar.gz"
        if (cd "${tmp}" && curl -fsSL --connect-timeout "${connect_timeout}" --max-time "${max_time}" -o musl.tar.gz "${url}"); then
          if sha256_matches "${tmp}/musl.tar.gz" "${sha256}"; then
            downloaded=1
            tarball="${tmp}/musl.tar.gz"
            break
          fi
          actual="$(file_sha256 "${tmp}/musl.tar.gz")"
          last_error="checksum mismatch for musl-${version}.tar.gz: expected ${sha256}, got ${actual:-unreadable}"
        else
          status=$?
          last_error="curl exited ${status}"
        fi
        echo "ensure_musl_tools: download attempt ${attempt}/${attempts} failed (${last_error}) [source $((idx + 1))/${source_count}: ${url}]" >&2
        if (( idx + 1 < source_count )); then
          echo "ensure_musl_tools: source $((idx + 1))/${source_count} failed; falling back to next source" >&2
        fi
      done
      if (( downloaded == 1 )); then
        break
      fi
      if (( attempt < attempts )); then
        remaining=$((deadline - SECONDS))
        if (( remaining <= 0 )); then
          deadline_exceeded=1
          last_error="total download budget of ${total_timeout}s exceeded"
          break
        fi
        sleep_for="${retry_delay}"
        if (( sleep_for > remaining )); then sleep_for="${remaining}"; fi
        echo "ensure_musl_tools: download attempt ${attempt}/${attempts} failed on all ${source_count} source(s); retrying in ${sleep_for}s" >&2
        sleep "${sleep_for}"
      fi
    done
    if (( downloaded != 1 )); then
      if (( deadline_exceeded == 1 )); then
        echo "::error::ensure_musl_tools: failed to download musl ${version}: ${last_error}; tried ${source_count} source(s): ${urls[*]}" >&2
      else
        echo "::error::ensure_musl_tools: failed to download musl ${version} after ${attempts} attempts (${last_error}); tried ${source_count} source(s): ${urls[*]}" >&2
      fi
      exit 1
    fi

    # Best-effort atomic cache write of the verified tarball. Cache failures
    # warn and continue; they never fail the build or bypass hash verification.
    if command -v cp >/dev/null 2>&1 && command -v mv >/dev/null 2>&1 && mkdir -p "${cache_dir}" 2>/dev/null; then
      cache_tmp="${cache_file}.tmp.$$"
      if cp "${tarball}" "${cache_tmp}" 2>/dev/null && mv -f "${cache_tmp}" "${cache_file}" 2>/dev/null; then
        echo "ensure_musl_tools: cached verified tarball at ${cache_file} (sha256 ${sha256})" >&2
      else
        rm -f "${cache_tmp}" 2>/dev/null || true
        echo "ensure_musl_tools: warning: could not write verified tarball cache at ${cache_file}; continuing without cache" >&2
      fi
    else
      echo "ensure_musl_tools: warning: could not prepare cache directory ${cache_dir}; continuing without cache" >&2
    fi
  fi
  tar --force-local -xzf "${tarball}" -C "${tmp}"
  rm -rf "$prefix"
  mkdir -p "${HOME}/.local"
  (cd "${tmp}/musl-${version}" && ./configure --prefix="$prefix" && make -j"$(nproc)" && make install)
fi
if [ -n "${GITHUB_PATH:-}" ]; then
  echo "${prefix}/bin" >> "${GITHUB_PATH}"
fi
