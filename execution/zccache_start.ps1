# Install and start the forge-ci/zccache 1.15.29 compiler cache (tag commit
# 22b12cdebf63d3339879749eb9eab4aa841f1fe2) on the Windows shards; the release
# archive is checked against its published SHA-256. ZCCACHE_MODE=COPY: hits are
# independent copies, never a link shared with the cache.
#
# The cache is an optimization, never a correctness dependency: when the
# download, the checksum, or the daemon start fails after bounded retries, the
# job continues WITHOUT it (RUSTC_WRAPPER is set empty, which the build tool
# treats as "no wrapper") and the job summary says so.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

$version = '1.15.29'
$url = "https://github.com/forge-ci/zccache/releases/download/$version/zccache-v$version-x86_64-pc-windows-msvc.zip"
$sha256 = '19b7e176d119da61a3589721454bf88b173a537ff7dbd30644fe8231643d9e2f'
$bin = Join-Path $env:RUNNER_TEMP 'zccache-bin'
$cacheDir = Join-Path $env:RUNNER_TEMP 'zccache-win'

function Stop-WithoutCache([string]$reason) {
  Write-Output "::warning::zccache unavailable ($reason); this job compiles without the compiler cache"
  Add-Content -Path $env:GITHUB_STEP_SUMMARY -Value "- zccache unavailable ($reason): compiled without the compiler cache"
  Add-Content -Path $env:GITHUB_ENV -Value 'RUSTC_WRAPPER='
  exit 0
}

New-Item -ItemType Directory -Force -Path $bin, $cacheDir | Out-Null
$archive = Join-Path $bin 'zccache.zip'
$downloaded = $false
for ($attempt = 1; $attempt -le 5; $attempt++) {
  try {
    Invoke-WebRequest -Uri $url -OutFile $archive -MaximumRetryCount 3 -RetryIntervalSec 2
    $downloaded = $true
    break
  } catch {
    Start-Sleep -Seconds (2 * $attempt)
  }
}
if (-not $downloaded) { Stop-WithoutCache 'download failed' }
$actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $archive).Hash.ToLowerInvariant()
if ($actual -ne $sha256) { Stop-WithoutCache "checksum mismatch ($actual)" }
try {
  # Windows' own bsdtar: a GNU tar earlier on PATH reads `C:` as a remote host.
  & (Join-Path $env:SystemRoot 'System32\tar.exe') -xzf $archive -C $bin --strip-components=1
  if ($LASTEXITCODE) { Stop-WithoutCache 'unpack failed' }
} catch {
  Stop-WithoutCache 'unpack failed'
}
Remove-Item -LiteralPath $archive -ErrorAction SilentlyContinue
$exe = Join-Path $bin 'zccache.exe'
$reported = (& $exe --version 2>$null | Out-String).Trim()
if ($reported -ne "zccache $version") { Stop-WithoutCache "unexpected version '$reported'" }

$env:ZCCACHE_CACHE_DIR = $cacheDir
$env:ZCCACHE_MODE = 'COPY'
# Bound the on-disk store so the saved Actions cache stays small next to the
# Linux zccache entries (repository cache limit: 10 GB).
$env:ZCCACHE_CACHE_SIZE_BYTES = '2147483648'

# Best effort: keep Defender's real-time scan off the cache and target dirs.
try {
  if (Get-Command Add-MpPreference -ErrorAction SilentlyContinue) {
    Add-MpPreference -ExclusionPath $cacheDir, (Join-Path $PWD 'target') -ErrorAction Stop
  }
} catch {
  Write-Output "Defender exclusion not applied: $($_.Exception.Message)"
}

$started = $false
for ($attempt = 1; $attempt -le 3; $attempt++) {
  & $exe start
  if ($LASTEXITCODE -eq 0) {
    & $exe status | Out-Null
    if ($LASTEXITCODE -eq 0) { $started = $true; break }
  }
  Write-Output "zccache start attempt $attempt failed; retrying"
  & $exe stop 2>$null | Out-Null
  Start-Sleep -Seconds (3 * $attempt)
}
if (-not $started) { Stop-WithoutCache 'daemon did not accept connections after 3 attempts' }

Add-Content -Path $env:GITHUB_PATH -Value $bin
@(
  "ZCCACHE_CACHE_DIR=$cacheDir"
  'ZCCACHE_MODE=COPY'
  'ZCCACHE_CACHE_SIZE_BYTES=2147483648'
  "RUSTC_WRAPPER=$exe"
) | Out-File -FilePath $env:GITHUB_ENV -Append -Encoding utf8
exit 0
