# 一键干净卸载 FastView 的全部注册表关联与快捷方式（零残留）
$ErrorActionPreference = "SilentlyContinue"
$exts = @(".jpg", ".jpeg", ".jfif", ".png", ".webp", ".gif", ".bmp", ".tif", ".tiff", ".ico", ".tga", ".qoi", ".svg", ".heic", ".heif", ".hif", ".avif")
$cadExts = @(".dwg", ".dxf")
$videoExts = @(".mp4", ".m4v", ".mpg", ".mpeg", ".mkv", ".mov", ".avi", ".wmv", ".flv", ".webm", ".ts", ".mts", ".m2ts", ".rmvb", ".3gp", ".vob")
$thumbExts = @(".heic", ".heif", ".hif", ".webp", ".svg", ".qoi", ".tga", ".pdf", ".dwg", ".dxf")
$thumbClsid = "{7F4E2B91-8A3C-4D6E-9B12-5C8A1E4F3D20}"
$thumbHandlerIid = "{E357FCCD-A995-4576-B01F-234630154E96}"
$progId = "FastView.Image"
$pdfProgId = "FastView.PDF"
$cadProgId = "FastView.CAD"
$videoProgId = "FastView.Video"
$classes = "HKCU:\Software\Classes"

Remove-Item -Path "$classes\$progId" -Recurse -Force
Remove-Item -Path "$classes\$pdfProgId" -Recurse -Force
Remove-Item -Path "$classes\$cadProgId" -Recurse -Force
Remove-Item -Path "$classes\$videoProgId" -Recurse -Force
Remove-Item -Path "$classes\Applications\fastview.exe" -Recurse -Force
Remove-Item -Path "HKCU:\Software\FastView" -Recurse -Force
Remove-ItemProperty -Path "HKCU:\Software\RegisteredApplications" -Name "FastView" -Force

foreach ($ext in $exts) {
    Remove-ItemProperty -Path "$classes\$ext\OpenWithProgids" -Name $progId -Force
    Remove-Item -Path "$classes\SystemFileAssociations\$ext\shell\FastViewOpen" -Recurse -Force
}

Remove-ItemProperty -Path "$classes\.pdf\OpenWithProgids" -Name $pdfProgId -Force
Remove-Item -Path "$classes\SystemFileAssociations\.pdf\shell\FastViewOpen" -Recurse -Force

foreach ($ext in $cadExts) {
    Remove-ItemProperty -Path "$classes\$ext\OpenWithProgids" -Name $cadProgId -Force
    Remove-Item -Path "$classes\SystemFileAssociations\$ext\shell\FastViewOpen" -Recurse -Force
}

foreach ($ext in $videoExts) {
    Remove-ItemProperty -Path "$classes\$ext\OpenWithProgids" -Name $videoProgId -Force
    Remove-Item -Path "$classes\SystemFileAssociations\$ext\shell\FastViewOpen" -Recurse -Force
}

Remove-Item -Path "$classes\Directory\shell\FastViewGallery" -Recurse -Force
Remove-Item -Path "$classes\Directory\Background\shell\FastViewGallery" -Recurse -Force

# 干净卸载 Windows 11 第一层现代右键菜单 Sparse Package 及公钥证书
Get-AppxPackage -Name "FastView.ShellExt" -ErrorAction SilentlyContinue | Remove-AppxPackage -ErrorAction SilentlyContinue
Get-ChildItem "Cert:\LocalMachine\TrustedPeople" -ErrorAction SilentlyContinue | Where-Object { $_.Subject -eq "CN=FastView" } | Remove-Item -Force -ErrorAction SilentlyContinue

Remove-Item -Path "$classes\CLSID\$thumbClsid" -Recurse -Force
Remove-Item -Path "HKLM:\Software\Classes\CLSID\$thumbClsid" -Recurse -Force
Remove-ItemProperty -Path "HKLM:\Software\Microsoft\Windows\CurrentVersion\Shell Extensions\Approved" -Name $thumbClsid -Force
foreach ($ext in $thumbExts) {
    $shEx = "$classes\$ext\ShellEx\$thumbHandlerIid"
    $cur = (Get-ItemProperty -Path $shEx -ErrorAction SilentlyContinue).'(default)'
    if ($cur -eq $thumbClsid) {
        Remove-Item -Path $shEx -Recurse -Force
    }
}

# 刷新资源管理器关联与缩略图缓存
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public class ShellUninstallRefresh {
    [DllImport("shell32.dll")]
    public static extern void SHChangeNotify(int wEventId, uint uFlags, IntPtr dwItem1, IntPtr dwItem2);
}
"@ -ErrorAction SilentlyContinue
try { [ShellUninstallRefresh]::SHChangeNotify(0x08000000, 0x0000, [IntPtr]::Zero, [IntPtr]::Zero) } catch {}

foreach ($lnkName in @("FastView 极速浏览.lnk", "FastView 极速看图.lnk")) {
    $startMenu = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\$lnkName"
    if (Test-Path $startMenu) { Remove-Item $startMenu -Force }
}

Write-Output "✅ 已彻底清理 FastView 的所有系统关联与快捷方式。"
