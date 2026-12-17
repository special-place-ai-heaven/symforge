#!/bin/bash
# Supply musl-gcc for the embed-musl job. Prefer the distro package when the
# runner allows package installation; otherwise build the pinned musl 1.2.6
# compiler from official source. Downloads retry a bounded number of times and
# every attempt must pass the pinned SHA-256 check before extraction.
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
  url="${MUSL_TARBALL_URL:-https://musl.libc.org/releases/musl-${version}.tar.gz}"
  attempts="${MUSL_DOWNLOAD_ATTEMPTS:-5}"
  retry_delay="${MUSL_RETRY_DELAY:-2}"
  if ! [[ "${attempts}" =~ ^[1-9][0-9]*$ ]]; then
    echo "::error::ensure_musl_tools: MUSL_DOWNLOAD_ATTEMPTS must be a positive integer (got '${attempts}')" >&2
    exit 1
  fi
  if ! [[ "${retry_delay}" =~ ^[0-9]+$ ]]; then
    echo "::error::ensure_musl_tools: MUSL_RETRY_DELAY must be a non-negative integer (got '${retry_delay}')" >&2
    exit 1
  fi
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  downloaded=0
  last_error="download failed"
  for ((attempt = 1; attempt <= attempts; attempt++)); do
    rm -f "${tmp}/musl.tar.gz"
    if (cd "${tmp}" && curl -fsSL --connect-timeout 20 --max-time 300 -o musl.tar.gz "${url}"); then
      if printf '%s  %s\n' "${sha256}" "${tmp}/musl.tar.gz" | sha256sum --check --strict >/dev/null 2>&1; then
        downloaded=1
        break
      fi
      actual="$(sha256sum "${tmp}/musl.tar.gz" | awk '{print $1}')"
      last_error="checksum mismatch for musl-${version}.tar.gz: expected ${sha256}, got ${actual}"
    else
      status=$?
      last_error="curl exited ${status}"
    fi
    if (( attempt < attempts )); then
      echo "ensure_musl_tools: download attempt ${attempt}/${attempts} failed (${last_error}); retrying in ${retry_delay}s" >&2
      sleep "${retry_delay}"
    fi
  done
  if (( downloaded != 1 )); then
    echo "::error::ensure_musl_tools: failed to download musl ${version} after ${attempts} attempts (${last_error})" >&2
    exit 1
  fi
  tar -xzf "${tmp}/musl.tar.gz" -C "$tmp"
  rm -rf "$prefix"
  mkdir -p "${HOME}/.local"
  (cd "${tmp}/musl-${version}" && ./configure --prefix="$prefix" && make -j"$(nproc)" && make install)
fi
if [ -n "${GITHUB_PATH:-}" ]; then
  echo "${prefix}/bin" >> "${GITHUB_PATH}"
fi
