$ErrorActionPreference = 'Stop'
$schema = Join-Path $PSScriptRoot '../../docs/archive/experiments/result.schema.json'
$base = Join-Path $PSScriptRoot '../results'
$retry = Get-Content "$base/recover-retry-162115-fd27d8/retry.json" -Raw | ConvertFrom-Json
$sample = Get-Content "$base/perf-161904-698147/samples.jsonl" -TotalCount 1 | ConvertFrom-Json
$ok = @{schema=1;operation='fixture';state='Ready';exit=0;requested='Lightweight';actual='Lightweight';warnings=@();path=$retry.path;stats=@{clonedBytes=$sample.length-$sample.written;writtenBytes=$sample.written;failed=0;skipped=0}}
$cancel = @{schema=1;operation='fixture';state='Cancelled';exit=$retry.exit;requested='Lightweight';actual=$null;warnings=@();error=@{kind='Cancelled';stage='Cloning'}}
$cases = @(
    @{data=$ok;expect=$true}
    @{data=$cancel;expect=$true}
    @{data=($cancel+@{path='partial'});expect=$false}
)
foreach ($change in @(@{actual='Standard'},@{exit=1},@{stats=@{failed=1;clonedBytes=1;writtenBytes=0;skipped=0}},@{requested='Auto';actual='Standard'},@{requested='Auto';actual='Standard';warnings=@('unsupported')})) {
    $item=$ok.Clone()
    foreach ($key in $change.Keys) { $item[$key]=$change[$key] }
    if ($item.actual -eq 'Standard') { $item.stats=@{clonedBytes=0;writtenBytes=0;failed=0;skipped=0} }
    $cases+=@{data=$item;expect=$change.ContainsKey('warnings')}
}
foreach ($case in $cases) {
    $case.actual=Test-Json -Json ($case.data | ConvertTo-Json -Depth 6) -SchemaFile $schema -ErrorAction SilentlyContinue
    if ($case.actual -ne $case.expect) { throw ($case | ConvertTo-Json -Depth 6) }
}
$cases | ConvertTo-Json -Depth 8 | Set-Content "$base/contract.json" -Encoding utf8
Write-Output "$($cases.Count) cases"
