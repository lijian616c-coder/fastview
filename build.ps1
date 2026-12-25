# 一键本地编译 FastView Release 版本并更新到根目录 fastview.exe（兼容 MSVC 与 GNU/GNULLVM）
$ErrorActionPreference = "Stop"
$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if (Test-Path $cargoBin) { $env:PATH = "$cargoBin;$env:PATH" }

Push-Location $PSScriptRoot
try {
    cargo build --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build 失败" }

    $candidates = @(
        ".\target\release\fastview.exe",
        ".\target\x86_64-pc-windows-gnullvm\release\fastview.exe",
        ".\target\x86_64-pc-windows-msvc\release\fastview.exe"
    )
    $built = $candidates | Where-Object { Test-Path $_ } | Sort-Object { (Get-Item $_).LastWriteTime } -Descending | Select-Object -First 1
    if (-not $built) { throw "未找到编译产物 fastview.exe" }

    Copy-Item $built ".\fastview.exe" -Force
    $sizeMB = [math]::Round((Get-Item ".\fastview.exe").Length / 1MB, 2)
    Write-Output "✅ 编译成功！输出: $PSScriptRoot\fastview.exe ($sizeMB MB)"
} finally {
    Pop-Location
}
