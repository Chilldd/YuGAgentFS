$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $false

$faultRoot = "R:\refs-poc\suppl\fault"
$refsCloneExe = "R:\refs-poc\tools\refs-clone\target\release\refs-clone.exe"
$resultsDir = "R:\refs-poc\results"

if (Test-Path $faultRoot) { Remove-Item $faultRoot -Recurse -Force }
New-Item -ItemType Directory -Path "$faultRoot\src" -Force | Out-Null

# Prepare small test source dir (10 files)
for ($i = 1; $i -le 10; $i++) {
    Set-Content "$faultRoot\src\file_$i.txt" ("content of file $i " * 500) -Encoding UTF8
}
$srcSampleHashBefore = (Get-FileHash "$faultRoot\src\file_1.txt" -Algorithm SHA256).Hash

$res = [ordered]@{}

# --- 4a. Process mid-flight kill (SIGKILL / Stop-Process -Force) ---
Write-Host "=== 4a. Mid-flight Process Kill & Recovery ==="
$bigSrc = "R:\refs-poc\suppl\full-base\target"
$bigSampleFile = (Get-ChildItem $bigSrc -Recurse -File | Select-Object -First 1).FullName
$bigSampleHashBefore = (Get-FileHash $bigSampleFile -Algorithm SHA256).Hash
$killDst = "$faultRoot\killed-dst"

$proc = Start-Process -FilePath $refsCloneExe -ArgumentList @($bigSrc, $killDst, "--threads", "8") -NoNewWindow -PassThru
Start-Sleep -Milliseconds 1500
$wasRunning = -not $proc.HasExited
if ($wasRunning) {
    Stop-Process -Id $proc.Id -Force
    $proc.WaitForExit()
}
$partialFiles = @(Get-ChildItem $killDst -Recurse -File -ErrorAction SilentlyContinue).Count
$bigSampleHashAfter = (Get-FileHash $bigSampleFile -Algorithm SHA256).Hash

# Recovery: remove partial dir and re-clone
$recSw = [System.Diagnostics.Stopwatch]::StartNew()
if (Test-Path $killDst) { Remove-Item $killDst -Recurse -Force }
$recStats = (& $refsCloneExe "$faultRoot\src" $killDst --threads 4) | ConvertFrom-Json
$recSw.Stop()
Remove-Item $killDst -Recurse -Force

$res["4a_process_kill"] = [ordered]@{
    killed_mid_flight      = $wasRunning
    partial_files_left     = $partialFiles
    source_intact_sha256   = ($bigSampleHashBefore -eq $bigSampleHashAfter)
    recovery_cloned_files  = $recStats.cloned_files
    recovery_failed_files  = $recStats.failed_files
    recovery_ok            = ($recStats.failed_files -eq 0 -and $recStats.cloned_files -eq 10)
}
Write-Host ("  4a: killed={0} | partialFiles={1} | sourceIntact={2} | recoveryOk={3}" -f $wasRunning, $partialFiles, $res["4a_process_kill"].source_intact_sha256, $res["4a_process_kill"].recovery_ok)

# --- 4b. File exclusively locked (ERROR_SHARING_VIOLATION = 32) ---
Write-Host "`n=== 4b. Locked File (FileShare.None) ==="
$lockDst = "$faultRoot\locked-dst"
$lockStream = [System.IO.File]::Open("$faultRoot\src\file_3.txt", [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)
try {
    $lockOut = & $refsCloneExe "$faultRoot\src" $lockDst --threads 4 --no-fallback 2>&1
    $lockExit = $LASTEXITCODE
} finally {
    $lockStream.Dispose()
}
$lockJson = ($lockOut | Where-Object { $_ -match '^\{' } | Select-Object -Last 1) | ConvertFrom-Json
Remove-Item $lockDst -Recurse -Force -ErrorAction SilentlyContinue
# Retry after unlock
$unlockStats = (& $refsCloneExe "$faultRoot\src" $lockDst --threads 4 --no-fallback) | ConvertFrom-Json
$unlockExit = $LASTEXITCODE
Remove-Item $lockDst -Recurse -Force -ErrorAction SilentlyContinue

$res["4b_file_locked"] = [ordered]@{
    locked_exit_code     = $lockExit
    locked_cloned_files  = $lockJson.cloned_files
    locked_failed_files  = $lockJson.failed_files
    locked_fail_samples  = $lockJson.fail_samples
    retry_after_unlock_ok = ($unlockExit -eq 0 -and $unlockStats.cloned_files -eq 10)
}
Write-Host ("  4b: exit={0} | failed={1} | sample={2} | retryOk={3}" -f $lockExit, $lockJson.failed_files, ($lockJson.fail_samples -join "; "), $res["4b_file_locked"].retry_after_unlock_ok)

# --- 4c. Permission Denied (ERROR_ACCESS_DENIED = 5) ---
Write-Host "`n=== 4c. Permission Denied (icacls deny read) ==="
$aclFile = "$faultRoot\src\file_5.txt"
$aclDst = "$faultRoot\acl-dst"
$user = "$env:USERDOMAIN\$env:USERNAME"
$null = & icacls $aclFile /deny "${user}:(R)" 2>&1
try {
    $aclOut = & $refsCloneExe "$faultRoot\src" $aclDst --threads 4 --no-fallback 2>&1
    $aclExit = $LASTEXITCODE
} finally {
    $null = & icacls $aclFile /remove:d $user 2>&1
}
$aclJson = ($aclOut | Where-Object { $_ -match '^\{' } | Select-Object -Last 1) | ConvertFrom-Json
Remove-Item $aclDst -Recurse -Force -ErrorAction SilentlyContinue
# Retry after ACL restored
$aclRetryStats = (& $refsCloneExe "$faultRoot\src" $aclDst --threads 4 --no-fallback) | ConvertFrom-Json
Remove-Item $aclDst -Recurse -Force -ErrorAction SilentlyContinue

$res["4c_permission_denied"] = [ordered]@{
    denied_exit_code      = $aclExit
    denied_cloned_files   = $aclJson.cloned_files
    denied_failed_files   = $aclJson.failed_files
    denied_fail_samples   = $aclJson.fail_samples
    retry_after_restore_ok = ($aclRetryStats.failed_files -eq 0 -and $aclRetryStats.cloned_files -eq 10)
}
Write-Host ("  4c: exit={0} | failed={1} | sample={2} | retryOk={3}" -f $aclExit, $aclJson.failed_files, ($aclJson.fail_samples -join "; "), $res["4c_permission_denied"].retry_after_restore_ok)

# --- 4d. Cross-volume failure (R: -> D:) & Disk Full (ERROR_DISK_FULL = 112) ---
Write-Host "`n=== 4d. Cross-Volume Failure & Disk Full (ERROR_DISK_FULL=112) ==="
$crossDst = "D:\Temp\refs-poc-cross-vol-test"
if (Test-Path $crossDst) { Remove-Item $crossDst -Recurse -Force }
$crossOut = & $refsCloneExe "$faultRoot\src" $crossDst --threads 4 --no-fallback 2>&1
$crossExit = $LASTEXITCODE
$crossJson = ($crossOut | Where-Object { $_ -match '^\{' } | Select-Object -Last 1) | ConvertFrom-Json
if (Test-Path $crossDst) { Remove-Item $crossDst -Recurse -Force }

# Safely trigger ERROR_DISK_FULL (112) via non-sparse SetEndOfFile(200GB) on 100GB R: volume (zero data written)
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class DiskFullProbe {
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern IntPtr CreateFileW(string fn, uint acc, uint share, IntPtr sec, uint disp, uint attr, IntPtr tmpl);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool SetFilePointerEx(IntPtr h, long dist, out long newPos, uint method);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool SetEndOfFile(IntPtr h);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool CloseHandle(IntPtr h);
    public static int Probe(string path, long bytes) {
        IntPtr h = CreateFileW(path, 0xC0000000, 0, IntPtr.Zero, 2, 0x80, IntPtr.Zero);
        if (h == new IntPtr(-1)) return Marshal.GetLastWin32Error();
        try {
            long pos;
            if (!SetFilePointerEx(h, bytes, out pos, 0)) return Marshal.GetLastWin32Error();
            if (!SetEndOfFile(h)) return Marshal.GetLastWin32Error();
            return 0;
        } finally { CloseHandle(h); }
    }
}
"@
$probeFile = "$faultRoot\disk_full_probe.bin"
$diskFullErr = [DiskFullProbe]::Probe($probeFile, 200L * 1024L * 1024L * 1024L)
$probeResidualSize = if (Test-Path $probeFile) { (Get-Item $probeFile).Length } else { -1 }
Remove-Item $probeFile -Force -ErrorAction SilentlyContinue

$res["4d_cross_vol_and_disk_full"] = [ordered]@{
    cross_vol_exit_code     = $crossExit
    cross_vol_cloned        = $crossJson.cloned_files
    cross_vol_failed        = $crossJson.failed_files
    cross_vol_fail_samples  = @($crossJson.fail_samples | Select-Object -First 3)
    disk_full_win32_error   = $diskFullErr
    disk_full_is_112        = ($diskFullErr -eq 112)
    disk_full_residual_bytes = $probeResidualSize
}
Write-Host ("  4d: crossVolExit={0} (failed={1}, sample={2}) | diskFullWin32Err={3} (residualBytes={4})" -f $crossExit, $crossJson.failed_files, ($crossJson.fail_samples | Select-Object -First 1), $diskFullErr, $probeResidualSize)

$srcSampleHashAfter = (Get-FileHash "$faultRoot\src\file_1.txt" -Algorithm SHA256).Hash
$res["source_dir_untouched"] = ($srcSampleHashBefore -eq $srcSampleHashAfter)

$res | ConvertTo-Json -Depth 10 | Set-Content "$resultsDir\suppl4-fault-recovery.json" -Encoding UTF8
Write-Host "=== Suppl 4 Complete ==="
