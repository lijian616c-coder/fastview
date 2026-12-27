# 一键干净卸载 FastView 的全部注册表关联与快捷方式（零残留）
$ErrorActionPreference = "SilentlyContinue"
$exts = @(".jpg", ".jpeg", ".jfif", ".png", ".webp", ".gif", ".bmp", ".tif", ".tiff", ".ico", ".tga", ".qoi", ".svg", ".heic", ".heif", ".hif", ".avif")
$cadExts = @(".dwg", ".dxf")
$videoExts = @(".mp4", ".m4v", ".mpg", ".mpeg", ".mkv", ".mov", ".avi", ".wmv", ".flv", ".webm", ".ts", ".mts", ".m2ts", ".rmvb", ".3gp", ".vob")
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

foreach ($lnkName in @("FastView 极速浏览.lnk", "FastView 极速看图.lnk")) {
    $startMenu = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\$lnkName"
    if (Test-Path $startMenu) { Remove-Item $startMenu -Force }
}

Write-Output "✅ 已彻底清理 FastView 的所有系统关联与快捷方式。"
