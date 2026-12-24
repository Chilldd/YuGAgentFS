param([string]$Folder)
$ErrorActionPreference = "Stop"
# 平铺语义样本专用，普通目录树另行测试。
foreach ($file in Get-ChildItem -LiteralPath $Folder -Force) {
    $reason = if ($file.Attributes -band [IO.FileAttributes]::ReparsePoint) { 'reparse' }
    elseif ($file.IsReadOnly) { 'readonly' }
    elseif ($file.LinkType -eq 'HardLink') { 'hardlink' }
    elseif ((Get-Acl -LiteralPath $file.FullName).AreAccessRulesProtected) { 'acl' }
    elseif (@(Get-Item -LiteralPath $file.FullName -Stream *).Count -gt 1) { 'ads' }
    elseif ((Get-FileIntegrity -FileName $file.FullName).Enabled) { 'integrity' }
    else { 'regular' }
    @{ file = $file.Name; reason = $reason } | ConvertTo-Json -Compress
}
