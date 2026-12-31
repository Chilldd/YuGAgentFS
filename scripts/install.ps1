#requires -Version 7.0
<#
.SYNOPSIS
    构建并安装当前工作树的 yugfs，校验 HEAD、PATH 和 Release 文件哈希。
.EXAMPLE
    pwsh -File .\scripts\install.ps1
#>
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Get-YugfsBuild([string]$Executable) {
    $json = & $Executable --version --json
    if ($LASTEXITCODE -ne 0) { throw "$Executable 无法返回版本信息。" }
    $result = $json | ConvertFrom-Json
    if (!$result.success -or $result.schemaVersion -ne 2 -or $result.data.buildProfile -ne 'release') {
        throw "$Executable 未通过 Release 版本和 CLI JSON v2 校验。"
    }
    return $result.data
}

Push-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)
try {
    $root = $env:CARGO_INSTALL_ROOT ?? $env:CARGO_HOME ?? (Join-Path $HOME '.cargo')
    $bin = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath((Join-Path $root 'bin'))
    $expected = Join-Path $bin 'yugfs.exe'
    $current = Get-Command yugfs -ErrorAction SilentlyContinue
    if ($current -and ($current.CommandType -ne 'Application' -or [IO.Path]::GetFullPath($current.Source) -ne $expected)) {
        throw "当前 yugfs 解析为 $($current.Definition)，请先确认 PATH 指向 $expected。"
    }
    if (!$current -and $bin -notin ($env:PATH -split ';' | ForEach-Object { $_.TrimEnd('\') })) {
        throw "请先将 $bin 加入 PATH。"
    }

    $head = git rev-parse --verify HEAD
    if ($LASTEXITCODE -ne 0) { throw '无法读取当前仓库 HEAD。' }
    $changes = git --no-optional-locks status --porcelain=v1 --untracked-files=normal
    if ($LASTEXITCODE -ne 0) { throw '无法读取工作树状态。' }
    $dirty = [bool]$changes
    if ($dirty) { Write-Warning '将安装当前工作树版本，包含未提交的修改。' }

    $metadata = cargo metadata --format-version 1 --locked --no-deps
    if ($LASTEXITCODE -ne 0) { throw '无法确定 Cargo 输出目录。' }
    $release = Join-Path ($metadata | ConvertFrom-Json).target_directory 'release\yugfs.exe'
    cargo build --release --locked -p yugfs
    if ($LASTEXITCODE -ne 0) { throw 'Release 构建失败，未安装。' }
    $build = Get-YugfsBuild $release
    if ($build.gitCommit -ne $head -or $build.gitDirty -ne $dirty) {
        throw '构建信息与 HEAD 或工作树状态不符，未安装。请检查构建环境及工作树。'
    }
    $hash = (Get-FileHash -LiteralPath $release -Algorithm SHA256).Hash

    cargo install --path crates/cli --locked --force --root $root
    if ($LASTEXITCODE -ne 0) { throw '安装失败，请检查目标文件是否被占用。' }
    $installed = [IO.Path]::GetFullPath((Get-Command yugfs).Source)
    if ($installed -ne $expected -or (Get-FileHash -LiteralPath $installed).Hash -ne $hash -or
        (Get-FileHash -LiteralPath $release).Hash -ne $hash) {
        throw "PATH 或文件哈希不匹配，请核对 $installed 和 $release。"
    }
    $version = Get-YugfsBuild $installed
    $finalHead = git rev-parse --verify HEAD
    if ($LASTEXITCODE -ne 0 -or $version.gitCommit -ne $finalHead -or $version.buildId -ne $build.buildId) {
        throw '安装版与当前 HEAD 或构建版本不一致。'
    }
    [pscustomobject]@{
        Path = $installed
        BuildId = $version.buildId
        GitCommit = $version.gitCommit
        GitDirty = $version.gitDirty
        SHA256 = $hash
    }
} finally {
    Pop-Location
}
