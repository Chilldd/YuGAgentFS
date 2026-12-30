<#
.SYNOPSIS
    在本机隔离 ReFS 测试卷上运行被默认 CI（NTFS）跳过的 #[ignore] 硬件与受管卷回归测试。
.DESCRIPTION
    默认显式关闭统计落盘（YUGFS_STATS=off），避免回归测试写入本机真实 observability.sqlite3。
    -ListOnly 可安全列出所有 #[ignore] 测试清单而不触碰任何磁盘卷。
.EXAMPLE
    pwsh -File scripts/test-refs.ps1 -ListOnly
.EXAMPLE
    pwsh -File scripts/test-refs.ps1 -VolumeId <隔离测试卷ID>
.EXAMPLE
    pwsh -File scripts/test-refs.ps1 -VolumeId <隔离测试卷ID> -Phase0Sandbox <4K_ReFS空目录> -Phase1ASandbox <ReFS空目录> -Phase1AVolumeDesc <卷描述JSON路径>
#>
[CmdletBinding()]
param(
    [string]$VolumeId,
    [string]$Phase0Sandbox,
    [string]$Phase1ASandbox,
    [string]$Phase1AVolumeDesc,
    [switch]$IncludeVolumeMountLifecycle,
    [switch]$EnableStats,
    [switch]$ListOnly
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Push-Location $repoRoot
try {
    if ($ListOnly) {
        Write-Host '=== #[ignore] ReFS / 受管卷回归清单 ===' -ForegroundColor Cyan
        & cargo test --workspace --locked -- --ignored --list
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        return
    }

    $ranAny = $false
    $prevStats = $env:YUGFS_STATS
    $prevTestId = $env:YUGFS_TEST_ID
    $prevP0 = $env:YUGFS_PHASE0_SANDBOX
    $prevP1a = $env:YUGFS_PHASE1A_SANDBOX
    $prevP1aDesc = $env:YUGFS_PHASE1A_VOLUME_DESC

    try {
        if (-not $EnableStats) {
            $env:YUGFS_STATS = 'off'
        }

        if ($VolumeId) {
            $env:YUGFS_TEST_ID = $VolumeId
            $ranAny = $true

            Write-Host "=== [1/3] yugfs-core ReFS 与安全回归 (YUGFS_TEST_ID=$VolumeId) ===" -ForegroundColor Cyan
            & cargo test -p yugfs-core --test refs --test security --locked -- --ignored --nocapture
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

            Write-Host "=== [2/3] yugfs CLI 工作空间真卷回归 (YUGFS_TEST_ID=$VolumeId) ===" -ForegroundColor Cyan
            & cargo test -p yugfs --test workspace --locked -- --ignored --nocapture
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

            if ($IncludeVolumeMountLifecycle) {
                Write-Host "=== [3/3] 受管卷卸载/重挂回归 (YUGFS_TEST_ID=$VolumeId) ===" -ForegroundColor Cyan
                & cargo test -p yugfs-core --lib volume::tests:: --locked -- --ignored --nocapture
                if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
            }
        }

        if ($Phase0Sandbox) {
            $env:YUGFS_PHASE0_SANDBOX = $Phase0Sandbox
            $ranAny = $true
            Write-Host "=== dedup_phase0 隔离 ReFS 回归 (YUGFS_PHASE0_SANDBOX=$Phase0Sandbox) ===" -ForegroundColor Cyan
            & cargo test -p yugfs-core --test dedup_phase0 --features fault-injection --locked -- --ignored --nocapture
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        }

        if ($Phase1ASandbox -or $Phase1AVolumeDesc) {
            if (-not ($Phase1ASandbox -and $Phase1AVolumeDesc)) {
                throw '运行 dedup_phase1a 回归需同时提供 -Phase1ASandbox 与 -Phase1AVolumeDesc。'
            }
            $env:YUGFS_PHASE1A_SANDBOX = $Phase1ASandbox
            $env:YUGFS_PHASE1A_VOLUME_DESC = $Phase1AVolumeDesc
            $ranAny = $true
            Write-Host "=== dedup_phase1a 隔离 ReFS 回归 ===" -ForegroundColor Cyan
            & cargo test -p yugfs --test dedup_phase1a --locked -- --ignored --nocapture
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        }

        if (-not $ranAny) {
            throw '请至少指定 -ListOnly、-VolumeId、-Phase0Sandbox 或 (-Phase1ASandbox + -Phase1AVolumeDesc)。'
        }
    }
    finally {
        $env:YUGFS_STATS = $prevStats
        $env:YUGFS_TEST_ID = $prevTestId
        $env:YUGFS_PHASE0_SANDBOX = $prevP0
        $env:YUGFS_PHASE1A_SANDBOX = $prevP1a
        $env:YUGFS_PHASE1A_VOLUME_DESC = $prevP1aDesc
    }
}
finally {
    Pop-Location
}
