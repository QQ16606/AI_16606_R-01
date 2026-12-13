# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 ZCQ_12088016606
#
# AI_16606 v1.1.0 构建脚本（Windows x64 / GNU 工具链）
#
# 用法：
#   powershell -ExecutionPolicy Bypass -File .\build.ps1
#   powershell -ExecutionPolicy Bypass -File .\build.ps1 -Cab D:\path\ffmpeg.cab
#
# 前置条件：
#   1) Rust：rustup + x86_64-pc-windows-gnu 目标（脚本会自动补 target）
#   2) MinGW-w64：提供 gcc / ar / windres（默认找 %USERPROFILE%\.mingw64\bin）
#   3) resources\ffmpeg.exe：gyan.dev 9.1 essentials 版（脚本用 makecab 打成 ffmpeg.cab）

param(
    [string]$Cab = "",
    [switch]$SkipCab,
    [switch]$Clean
)

$ErrorActionPreference = "Stop"
$root = $PSScriptRoot

function Say($msg) { Write-Host "[build] $msg" -ForegroundColor Cyan }
function Die($msg) { Write-Host "[build][错误] $msg" -ForegroundColor Red; exit 1 }

# 原生程序（rustup / makecab / expand / cargo）会把进度写到 stderr，
# 在 $ErrorActionPreference='Stop' 下会被当成致命错误直接中断构建，
# 所以统一走这个包装器：临时降级 EAP，返回真实退出码。
function Invoke-Native {
    param([scriptblock]$Command)
    $prev = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & $Command
        return $LASTEXITCODE
    } finally { $ErrorActionPreference = $prev }
}

# ---------- 1. 工具链 ----------
$mingwCandidates = @(
    "$env:USERPROFILE\.mingw64\bin",
    "C:\mingw64\bin",
    "C:\msys64\mingw64\bin",
    "C:\Program Files\mingw64\bin"
)
$mingw = $mingwCandidates | Where-Object { Test-Path (Join-Path $_ "gcc.exe") } | Select-Object -First 1
if (-not $mingw) { Die "未找到 MinGW-w64（需要 gcc.exe / windres.exe）。请装 winlibs 或 msys2 后重试。" }
$env:PATH = "$mingw;$env:PATH"
Say "MinGW: $mingw"

$cargo = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
if (-not (Test-Path $cargo)) { $cargo = "cargo" }
$rustup = Join-Path $env:USERPROFILE ".cargo\bin\rustup.exe"
if (Test-Path $rustup) {
    Invoke-Native { & $rustup target add x86_64-pc-windows-gnu *> $null } | Out-Null
}
$env:MINGW_WINDRES = Join-Path $mingw "windres.exe"

$target = "x86_64-pc-windows-gnu"

# GNU 链接器配置（不改全局配置时用环境变量最省事）
$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = Join-Path $mingw "gcc.exe"
$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_AR = Join-Path $mingw "ar.exe"

# ---------- 2. 内嵌 ffmpeg（cab） ----------
$resDir = Join-Path $root "resources"
$cabPath = if ($Cab) { $Cab } else { Join-Path $resDir "ffmpeg.cab" }
$exePath = Join-Path $resDir "ffmpeg.exe"
$lenPath = Join-Path $resDir "ffmpeg.len"

if (-not $SkipCab -and -not (Test-Path $cabPath)) {
    # 优先从 Release 拉 3 个分片（单包 >18MB 会被中间链路掐断，故分片分发）
    if (-not (Test-Path $exePath)) {
        Say "resources\ffmpeg.cab 缺失，从 Release v1.1.0 下载分片并拼接…"
        $relBase = "https://github.com/QQ16606/AI_16606_R-01/releases/download/v1.1.0"
        $shaFile = Join-Path $resDir "ffmpeg.cab.sha256"
        $want = if (Test-Path $shaFile) { ((Get-Content $shaFile -Raw) -split '\s+')[0].ToLower() } else { "" }
        $tmpDir = Join-Path $env:TEMP ("prostream-cab-" + [guid]::NewGuid().ToString("N"))
        New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
        $fs = [IO.File]::Create($cabPath)
        try {
            foreach ($i in 1..3) {
                $p = Join-Path $tmpDir "part$i"
                Invoke-WebRequest -Uri "$relBase/ffmpeg.cab.part$i" -OutFile $p -UseBasicParsing
                $bytes = [IO.File]::ReadAllBytes($p)
                $fs.Write($bytes, 0, $bytes.Length)
                Say ("  part{0}: {1:N0} B" -f $i, $bytes.Length)
            }
        } finally {
            $fs.Dispose()
            Remove-Item $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
        }
        if ($want) {
            $got = (Get-FileHash $cabPath -Algorithm SHA256).Hash.ToLower()
            if ($got -ne $want) {
                Remove-Item $cabPath -Force -ErrorAction SilentlyContinue
                Die "分片拼接后 SHA256 不符：$got != $want"
            }
            Say "分片拼接完成，SHA256 校验通过"
        }
    }

    if (-not (Test-Path $cabPath) -and (Test-Path $exePath)) {
        Say "用 makecab 生成 ffmpeg.cab（LZX / 21）…"
        $makecab = Join-Path $env:SystemRoot "System32\makecab.exe"
        Push-Location $resDir
        try {
            Invoke-Native {
                & $makecab /D CompressionType=LZX /D CompressionMemory=21 /D MaxDiskSize=0 `
                    "ffmpeg.exe" "ffmpeg.cab"
            } | Out-Null
            if (-not (Test-Path $cabPath)) { Die "makecab 未生成 ffmpeg.cab" }
        } finally { Pop-Location }
    }

    if (-not (Test-Path $cabPath)) {
        Die @"
缺少 resources\ffmpeg.cab（也不存在 resources\ffmpeg.exe，且 Release 分片下载失败）。
请下载 gyan.dev 的 ffmpeg 9.1 essentials build：
  https://www.gyan.dev/ffmpeg/builds/  ->  ffmpeg-release-essentials.zip
解压后把 bin\ffmpeg.exe 复制到 resources\ffmpeg.exe，再重跑本脚本。
"@
    }
}

if (Test-Path $cabPath) {
    # 记录 cab 解压后的 ffmpeg.exe 字节数，供 src/ffmpeg.rs 校验释放结果
    $tmp = Join-Path $env:TEMP ("prostream-len-" + [guid]::NewGuid().ToString("N") + ".exe")
    Invoke-Native { & "$env:SystemRoot\System32\expand.exe" "$cabPath" "$tmp" *> $null } | Out-Null
    if (Test-Path $tmp) {
        (Get-Item $tmp).Length | Out-File -FilePath $lenPath -Encoding ascii -NoNewline
        Remove-Item $tmp -Force
        Say ("内嵌 ffmpeg 解压后 {0:N0} 字节" -f [int64](Get-Content $lenPath -Raw))
    } else {
        Die "expand 解码 ffmpeg.cab 失败，cab 可能损坏"
    }
}

# ---------- 3. 编译 ----------
if ($Clean) {
    Say "清理 target…"
    Remove-Item (Join-Path $root "target") -Recurse -Force -ErrorAction SilentlyContinue
}

Push-Location $root
try {
    Say "cargo build --release --target $target"
    $code = Invoke-Native { & $cargo build --release --target $target }
    if ($code -ne 0) { Die "cargo build 失败，退出码 $code" }

    $built = Join-Path $root "target\$target\release\AI_16606.exe"
    if (-not (Test-Path $built)) { Die "构建产物不存在：$built" }
    $dist = Join-Path $root "dist"
    New-Item -ItemType Directory -Force -Path $dist | Out-Null
    Copy-Item $built (Join-Path $dist "AI_16606.exe") -Force

    $hash = (Get-FileHash (Join-Path $dist "AI_16606.exe") -Algorithm SHA256).Hash.ToLower()
    $size = (Get-Item (Join-Path $dist "AI_16606.exe")).Length
    Say ("完成：dist\AI_16606.exe  {0:N0} 字节" -f $size)
    Say "SHA256: $hash"
    "$hash  AI_16606.exe" | Out-File -FilePath (Join-Path $dist "AI_16606.exe.sha256") -Encoding ascii
} finally { Pop-Location }
