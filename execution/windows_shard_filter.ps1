# Print the nextest filterset for one Windows shard, balanced by measured duration.
#
# The windows-native shards used `--partition slice:i/3`, which deals tests
# round-robin by position. Four long tests that run with the machine to
# themselves landed in the same slice, so that shard finished 1-3 minutes after
# the others. This assigns whole units (an integration-test binary, or one
# module of the symforge unit tests) from execution/windows-shard-map.txt.
#
# Every test belongs to exactly one unit, and every unit goes to exactly one
# shard, so the three shards together run the same set as the unsliced suite.
# A unit missing from the map (a new test binary or module) goes to shard
# 1 + (sha256(unit) mod 3).
#
# Usage: windows_shard_filter.ps1 -Shard <1..3> -List <nextest-list.json>
# The JSON is the output of `cargo nextest list --message-format json`.
#
# Refresh the map: take the PASS lines of the three windows-native shards from
# a few green runs, take each test's median duration, give each unit the cost
# sum(duration / 5.6) plus the full duration of the tests that run alone
# (today: ccr_retrieve search_text_ccr_stores_and_retrieves, session_cache_hit
# evicted_ccr_blob_turns_cache_hit_into_miss, watcher_aap_shaped_fixture
# aap_smoke_no_destruction, checkpoint_fairness
# slow_periodic_dismissal_reconcile_does_not_block_code_mode_reads), then deal
# units largest-cost first onto the least-loaded shard.
param(
  [Parameter(Mandatory = $true)][ValidateRange(1, 3)][int]$Shard,
  [Parameter(Mandatory = $true)][string]$List,
  [string]$Map = (Join-Path $PSScriptRoot 'windows-shard-map.txt')
)
$ErrorActionPreference = 'Stop'

$table = @{}
foreach ($raw in Get-Content -LiteralPath $Map) {
  $line = ($raw -split '#', 2)[0].Trim()
  if (-not $line) { continue }
  $parts = $line -split '\s+', 2
  $owner = [int]$parts[0]
  $unit = $parts[1].Trim()
  if ($owner -lt 1 -or $owner -gt 3 -or $table.ContainsKey($unit)) {
    throw "bad map line: $raw"
  }
  $table[$unit] = $owner
}

function Get-Unit([string]$BinaryId, [string]$Kind, [string]$Name) {
  if (($Kind -eq 'lib' -or $Kind -eq 'bin') -and $BinaryId -eq 'symforge') {
    $parts = $Name -split '::'
    if ($parts[0] -eq 'internals' -and $parts.Count -gt 1) { return 'lib:internals::' + $parts[1] }
    return 'lib:' + $parts[0]
  }
  return $BinaryId
}

function Get-Shard([string]$Unit) {
  if ($table.ContainsKey($Unit)) { return [int]$table[$Unit] }
  $sha = [System.Security.Cryptography.SHA256]::Create()
  $bytes = $sha.ComputeHash([System.Text.Encoding]::UTF8.GetBytes($Unit))
  $n = [uint64]0
  for ($i = 0; $i -lt 8; $i++) { $n = ($n -shl 8) -bor [uint64]$bytes[$i] }
  return [int](1 + ($n % 3))
}

$listing = Get-Content -LiteralPath $List -Raw | ConvertFrom-Json
$counts = @{ 1 = 0; 2 = 0; 3 = 0 }
$units = @{ 1 = @{}; 2 = @{}; 3 = @{} }
foreach ($suite in $listing.'rust-suites'.PSObject.Properties) {
  $s = $suite.Value
  foreach ($case in $s.testcases.PSObject.Properties) {
    $unit = Get-Unit $s.'binary-id' $s.kind $case.Name
    $owner = Get-Shard $unit
    $units[$owner][$unit] = $true
    if (-not $case.Value.ignored) { $counts[$owner]++ }
  }
}
$total = $counts[1] + $counts[2] + $counts[3]
if ($total -eq 0 -or $counts[$Shard] -eq 0) {
  throw "shard ${Shard}: no tests assigned (counts $($counts[1])/$($counts[2])/$($counts[3]))"
}

$terms = @()
$libs = @($units[$Shard].Keys | Where-Object { $_.StartsWith('lib:') } | ForEach-Object { $_.Substring(4) } | Sort-Object)
if ($libs.Count -gt 0) {
  $alt = ($libs | ForEach-Object { [regex]::Escape($_) }) -join '|'
  $terms += "(binary(=symforge) and test(/^($alt)(`$|::)/))"
}
foreach ($b in @($units[$Shard].Keys | Where-Object { -not $_.StartsWith('lib:') } | Sort-Object)) {
  if ($b -notmatch '^[A-Za-z0-9_:.-]+$') { throw "unexpected binary id: $b" }
  # binary() matches the binary name (aap_harness_preset); the id is
  # symforge::aap_harness_preset, so match on binary_id().
  $terms += "binary_id(=$b)"
}
[Console]::Error.WriteLine("shard $Shard/3: $($counts[$Shard]) of $total runnable tests; per shard $($counts[1])/$($counts[2])/$($counts[3])")
Write-Output ($terms -join ' + ')
