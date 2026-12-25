# 仅对本机已核实的 YuGFS 工作卷运行在线 ReTrim。无参数仅采样。
param([switch]$Run)
$ErrorActionPreference='Stop'
$id='\\?\Volume{5d918bd8-d422-42d3-b6d4-0c6f42a68161}\'
$image='D:\YuG-Workspaces\storage.vhdx'
$disk=Get-DiskImage -ImagePath $image | Get-Disk
$v=$disk | Get-Partition | Get-Volume | Where-Object Path -eq $id
if ($disk.IsReadOnly -or $disk.IsOffline -or $v.FileSystem -ne 'ReFS'){throw '卷身份或状态不符'}
$dir=Join-Path $PSScriptRoot "../results/trim-$([guid]::NewGuid().ToString('N').Substring(0,8))"
New-Item -ItemType Directory -Path $dir
function Measure-WorkVolume($stage){
    $r=yugfs doctor --json | ConvertFrom-Json
    $c=$r.data.currentCapacity
    if(!$r.success -or $c.volumeGuid -ne $id){throw '工作目录不在目标卷上'}
    $row=[ordered]@{time=[datetime]::UtcNow;stage=$stage;allocated=$c.hostAllocatedBytes;length=$c.imageLength;free=$c.hostFreeBytes;used=$c.volumeUsedBytes}
    $row | ConvertTo-Json -Compress | Tee-Object -FilePath "$dir/samples.jsonl" -Append
}
Measure-WorkVolume 'before'
if(!$Run){return}
Start-Sleep 2
Measure-WorkVolume 'idle'
$timer=[diagnostics.stopwatch]::StartNew()
try {
    Optimize-Volume -InputObject $v -ReTrim -Verbose -ErrorAction Stop 4>&1 | Tee-Object "$dir/retrim.log"
} catch {
    $_ | Out-String | Tee-Object "$dir/error.log"
    throw
} finally {
    $timer.Stop()
    "elapsedMs=$($timer.ElapsedMilliseconds)" | Tee-Object "$dir/time.log"
    Measure-WorkVolume 'after'
}
foreach($delay in 2,8,20,30){
    Start-Sleep $delay
    Measure-WorkVolume "wait+$delay"
}
