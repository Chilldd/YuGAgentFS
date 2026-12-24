param([int]$RootId)
$ErrorActionPreference = "Stop"
$known = @{$RootId = $true}
while (Get-Process -Id $RootId -ErrorAction SilentlyContinue) {
    $rows = Get-CimInstance Win32_Process -Filter "Name='node.exe' or Name='nsh.exe' or Name='cargo.exe' or Name='rustc.exe' or Name='sccache.exe' or Name='rustup.exe'"
    foreach ($item in $rows | Sort-Object CreationDate) {
        $id = [int]$item.ProcessId
        if ($known[[int]$item.ParentProcessId] -and !$known[$id]) {
            $known[$id] = $true
            [ordered]@{
                pid = $id
                parent = $item.ParentProcessId
                path = $item.ExecutablePath
                args = if ($item.Name -eq 'cargo.exe') { $item.CommandLine }
            } | ConvertTo-Json -Compress
        }
    }
    Start-Sleep -Milliseconds 80
}
