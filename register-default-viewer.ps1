# 一键将 FastView 注册为 Windows 图片打开方式、右键菜单及开始菜单快捷方式（纯用户级 HKCU，绿色无污染）
$ErrorActionPreference = "Stop"

$exe = Join-Path $PSScriptRoot "fastview.exe"
$ico = Join-Path $PSScriptRoot "assets\fastview.ico"
if (-not (Test-Path $exe)) {
    throw "未找到 $exe，请先编译生成 fastview.exe"
}

$exts = @(".jpg", ".jpeg", ".jfif", ".png", ".webp", ".gif", ".bmp", ".tif", ".tiff", ".ico", ".tga", ".qoi", ".svg", ".heic", ".heif", ".hif", ".avif")
$cadExts = @(".dwg", ".dxf")
$videoExts = @(".mp4", ".m4v", ".mpg", ".mpeg", ".mkv", ".mov", ".avi", ".wmv", ".flv", ".webm", ".ts", ".mts", ".m2ts", ".rmvb", ".3gp", ".vob")
$progId = "FastView.Image"
$pdfProgId = "FastView.PDF"
$cadProgId = "FastView.CAD"
$videoProgId = "FastView.Video"
$classes = "HKCU:\Software\Classes"
$iconSpec = "`"$exe`",0"

Write-Output ">>> 1. 注册 ProgID ($progId / $pdfProgId / $cadProgId / $videoProgId) 与 Applications\fastview.exe..."
New-Item -Path "$classes\$progId\DefaultIcon" -Force | Out-Null
Set-ItemProperty -Path "$classes\$progId" -Name "(Default)" -Value "FastView 图像文件"
Set-ItemProperty -Path "$classes\$progId\DefaultIcon" -Name "(Default)" -Value $iconSpec
New-Item -Path "$classes\$progId\shell\open\command" -Force | Out-Null
Set-ItemProperty -Path "$classes\$progId\shell\open\command" -Name "(Default)" -Value "`"$exe`" `"%1`""

New-Item -Path "$classes\$pdfProgId\DefaultIcon" -Force | Out-Null
Set-ItemProperty -Path "$classes\$pdfProgId" -Name "(Default)" -Value "FastView PDF 文档"
Set-ItemProperty -Path "$classes\$pdfProgId\DefaultIcon" -Name "(Default)" -Value $iconSpec
New-Item -Path "$classes\$pdfProgId\shell\open\command" -Force | Out-Null
Set-ItemProperty -Path "$classes\$pdfProgId\shell\open\command" -Name "(Default)" -Value "`"$exe`" `"%1`""

New-Item -Path "$classes\$cadProgId\DefaultIcon" -Force | Out-Null
Set-ItemProperty -Path "$classes\$cadProgId" -Name "(Default)" -Value "FastView CAD 2D 图纸"
Set-ItemProperty -Path "$classes\$cadProgId\DefaultIcon" -Name "(Default)" -Value $iconSpec
New-Item -Path "$classes\$cadProgId\shell\open\command" -Force | Out-Null
Set-ItemProperty -Path "$classes\$cadProgId\shell\open\command" -Name "(Default)" -Value "`"$exe`" `"%1`""

New-Item -Path "$classes\$videoProgId\DefaultIcon" -Force | Out-Null
Set-ItemProperty -Path "$classes\$videoProgId" -Name "(Default)" -Value "FastView 视频媒体"
Set-ItemProperty -Path "$classes\$videoProgId\DefaultIcon" -Name "(Default)" -Value $iconSpec
New-Item -Path "$classes\$videoProgId\shell\open\command" -Force | Out-Null
Set-ItemProperty -Path "$classes\$videoProgId\shell\open\command" -Name "(Default)" -Value "`"$exe`" `"%1`""

New-Item -Path "$classes\Applications\fastview.exe\DefaultIcon" -Force | Out-Null
Set-ItemProperty -Path "$classes\Applications\fastview.exe" -Name "FriendlyAppName" -Value "FastView 极速浏览"
Set-ItemProperty -Path "$classes\Applications\fastview.exe\DefaultIcon" -Name "(Default)" -Value $iconSpec
New-Item -Path "$classes\Applications\fastview.exe\shell\open\command" -Force | Out-Null
Set-ItemProperty -Path "$classes\Applications\fastview.exe\shell\open\command" -Name "(Default)" -Value "`"$exe`" `"%1`""

Write-Output ">>> 2. 注册所有常见图片、视频、.pdf 及 .dwg/.dxf 的打开方式与右键菜单..."
$capKey = "HKCU:\Software\FastView\Capabilities"
New-Item -Path "$capKey\FileAssociations" -Force | Out-Null
Set-ItemProperty -Path $capKey -Name "ApplicationName" -Value "FastView 极速浏览"
Set-ItemProperty -Path $capKey -Name "ApplicationDescription" -Value "极速纯净的 Rust GPU 原生图片、视频、PDF 与 CAD 查看器"
Set-ItemProperty -Path $capKey -Name "ApplicationIcon" -Value $iconSpec
New-Item -Path "HKCU:\Software\RegisteredApplications" -Force | Out-Null
Set-ItemProperty -Path "HKCU:\Software\RegisteredApplications" -Name "FastView" -Value "Software\FastView\Capabilities"

foreach ($ext in $exts) {
    # OpenWithProgids（加入系统“打开方式”与“默认应用”列表）
    New-Item -Path "$classes\$ext\OpenWithProgids" -Force | Out-Null
    New-ItemProperty -Path "$classes\$ext\OpenWithProgids" -Name $progId -PropertyType String -Value "" -Force | Out-Null

    # RegisteredApplications 文件关联声明
    Set-ItemProperty -Path "$capKey\FileAssociations" -Name $ext -Value $progId

    # 图片右键快捷菜单“使用 FastView 极速浏览打开”
    $ctx = "$classes\SystemFileAssociations\$ext\shell\FastViewOpen"
    New-Item -Path "$ctx\command" -Force | Out-Null
    Set-ItemProperty -Path $ctx -Name "(Default)" -Value "使用 FastView 极速浏览打开"
    Set-ItemProperty -Path $ctx -Name "Icon" -Value $iconSpec
    Set-ItemProperty -Path "$ctx\command" -Name "(Default)" -Value "`"$exe`" `"%1`""
}

# 为 .pdf 注册“打开方式”与右键快捷菜单（不抢占你现有的默认 PDF 阅读器）
New-Item -Path "$classes\.pdf\OpenWithProgids" -Force | Out-Null
New-ItemProperty -Path "$classes\.pdf\OpenWithProgids" -Name $pdfProgId -PropertyType String -Value "" -Force | Out-Null
Set-ItemProperty -Path "$capKey\FileAssociations" -Name ".pdf" -Value $pdfProgId
$pdfCtx = "$classes\SystemFileAssociations\.pdf\shell\FastViewOpen"
New-Item -Path "$pdfCtx\command" -Force | Out-Null
Set-ItemProperty -Path $pdfCtx -Name "(Default)" -Value "使用 FastView 极速浏览打开"
Set-ItemProperty -Path $pdfCtx -Name "Icon" -Value $iconSpec
Set-ItemProperty -Path "$pdfCtx\command" -Name "(Default)" -Value "`"$exe`" `"%1`""

# 为 .dwg / .dxf 注册“打开方式”与右键快捷菜单（不抢占你现有的默认 CAD 软件）
foreach ($ext in $cadExts) {
    New-Item -Path "$classes\$ext\OpenWithProgids" -Force | Out-Null
    New-ItemProperty -Path "$classes\$ext\OpenWithProgids" -Name $cadProgId -PropertyType String -Value "" -Force | Out-Null
    Set-ItemProperty -Path "$capKey\FileAssociations" -Name $ext -Value $cadProgId
    $cadCtx = "$classes\SystemFileAssociations\$ext\shell\FastViewOpen"
    New-Item -Path "$cadCtx\command" -Force | Out-Null
    Set-ItemProperty -Path $cadCtx -Name "(Default)" -Value "使用 FastView 极速浏览打开"
    Set-ItemProperty -Path $cadCtx -Name "Icon" -Value $iconSpec
    Set-ItemProperty -Path "$cadCtx\command" -Name "(Default)" -Value "`"$exe`" `"%1`""
}

# 为常见视频格式注册“打开方式”与右键快捷菜单（不抢占你现有的默认视频播放器）
foreach ($ext in $videoExts) {
    New-Item -Path "$classes\$ext\OpenWithProgids" -Force | Out-Null
    New-ItemProperty -Path "$classes\$ext\OpenWithProgids" -Name $videoProgId -PropertyType String -Value "" -Force | Out-Null
    Set-ItemProperty -Path "$capKey\FileAssociations" -Name $ext -Value $videoProgId
    $vidCtx = "$classes\SystemFileAssociations\$ext\shell\FastViewOpen"
    New-Item -Path "$vidCtx\command" -Force | Out-Null
    Set-ItemProperty -Path $vidCtx -Name "(Default)" -Value "使用 FastView 极速播放"
    Set-ItemProperty -Path $vidCtx -Name "Icon" -Value $iconSpec
    Set-ItemProperty -Path "$vidCtx\command" -Name "(Default)" -Value "`"$exe`" `"%1`""
}

Write-Output ">>> 3. 更新开始菜单快捷方式（绑定全新 LOGO 图标）..."
$oldStartMenu = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\FastView 极速看图.lnk"
if (Test-Path $oldStartMenu) { Remove-Item $oldStartMenu -Force -ErrorAction SilentlyContinue }
$startMenu = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\FastView 极速浏览.lnk"
$ws = New-Object -ComObject WScript.Shell
$sc = $ws.CreateShortcut($startMenu)
$sc.TargetPath = $exe
$sc.WorkingDirectory = $PSScriptRoot
$sc.IconLocation = if (Test-Path $ico) { $ico } else { $iconSpec }
$sc.Description = "FastView 极速浏览（Rust 原生 GPU 全能查看器）"
$sc.Save()

Write-Output ">>> 4. 通知 Windows 资源管理器立即刷新图标缓存 (SHChangeNotify)..."
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public class ShellIconRefresh {
    [DllImport("shell32.dll")]
    public static extern void SHChangeNotify(int wEventId, uint uFlags, IntPtr dwItem1, IntPtr dwItem2);
}
"@
[ShellIconRefresh]::SHChangeNotify(0x08000000, 0x0000, [IntPtr]::Zero, [IntPtr]::Zero)

Write-Output ""
Write-Output "✅ 注册与图标缓存刷新完成！"
