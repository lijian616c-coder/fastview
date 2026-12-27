# 一键将 FastView 注册为 Windows 图片打开方式、右键菜单及开始菜单快捷方式（纯用户级 HKCU，绿色无污染）
$ErrorActionPreference = "Stop"

$exe = Join-Path $PSScriptRoot "fastview.exe"
$thumbDll = Join-Path $PSScriptRoot "fastview_thumb.dll"
$ico = Join-Path $PSScriptRoot "assets\fastview.ico"
if (-not (Test-Path $exe)) {
    throw "未找到 $exe，请先编译生成 fastview.exe"
}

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

# 为文件夹与目录空白处注册右键菜单“使用 FastView 极速图库打开”（多核并发缩略图墙）
$dirCtx = "$classes\Directory\shell\FastViewGallery"
New-Item -Path "$dirCtx\command" -Force | Out-Null
Set-ItemProperty -Path $dirCtx -Name "(Default)" -Value "使用 FastView 极速图库打开"
Set-ItemProperty -Path $dirCtx -Name "Icon" -Value $iconSpec
Set-ItemProperty -Path "$dirCtx\command" -Name "(Default)" -Value "`"$exe`" `"%1`""

$dirBgCtx = "$classes\Directory\Background\shell\FastViewGallery"
New-Item -Path "$dirBgCtx\command" -Force | Out-Null
Set-ItemProperty -Path $dirBgCtx -Name "(Default)" -Value "使用 FastView 极速图库打开"
Set-ItemProperty -Path $dirBgCtx -Name "Icon" -Value $iconSpec
Set-ItemProperty -Path "$dirBgCtx\command" -Name "(Default)" -Value "`"$exe`" `"%V`""

Write-Output ">>> 3. 注册 Windows 资源管理器原生极速缩略图扩展 (fastview_thumb.dll)..."
if (Test-Path $thumbDll) {
    $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    # 授予 Windows 隔离代理进程 (dllhost.exe / AppContainer) 对程序目录及 DLL 的只读执行权限
    & icacls $PSScriptRoot /grant "*S-1-15-2-1:(OI)(CI)(RX)" /Q | Out-Null
    & icacls $thumbDll /grant "*S-1-15-2-1:(RX)" /Q | Out-Null

    if ($isAdmin) {
        # 按微软安全规范将 CLSID 写入 HKLM 并加入 Approved 白名单，使插件安全运行在独立隔离进程 dllhost.exe 中
        $hklmClsid = "HKLM:\Software\Classes\CLSID\$thumbClsid"
        New-Item -Path "$hklmClsid\InprocServer32" -Force | Out-Null
        Set-ItemProperty -Path $hklmClsid -Name "(Default)" -Value "FastView 极速缩略图引擎"
        Set-ItemProperty -Path "$hklmClsid\InprocServer32" -Name "(Default)" -Value $thumbDll
        Set-ItemProperty -Path "$hklmClsid\InprocServer32" -Name "ThreadingModel" -Value "Both"

        $approvedKey = "HKLM:\Software\Microsoft\Windows\CurrentVersion\Shell Extensions\Approved"
        New-Item -Path $approvedKey -Force | Out-Null
        Set-ItemProperty -Path $approvedKey -Name $thumbClsid -Value "FastView 极速缩略图引擎"

        # 清理可能残留的旧 HKCU CLSID，统一由 HKLM 沙盒代理激活
        Remove-Item -Path "$classes\CLSID\$thumbClsid" -Recurse -Force -ErrorAction SilentlyContinue

        foreach ($ext in $thumbExts) {
            $shEx = "$classes\$ext\ShellEx\$thumbHandlerIid"
            New-Item -Path $shEx -Force | Out-Null
            Set-ItemProperty -Path $shEx -Name "(Default)" -Value $thumbClsid
        }
        Write-Output "   ✅ 已启用资源管理器极速缩略图加速（独立沙盒 dllhost.exe）：$($thumbExts -join ' ')"

        # 3B. 注册 Windows 11 第一层现代右键菜单（Sparse Package + IExplorerCommand，与 Bandizip / 终端并列）
        $msixPath = Join-Path $PSScriptRoot "fastview_shell.msix"
        $cerPath = Join-Path $PSScriptRoot "fastview_shell.cer"
        $manifestDir = Join-Path $PSScriptRoot "shell-pkg"
        $osBuild = [System.Environment]::OSVersion.Version.Build
        if ($osBuild -ge 22000) {
            Write-Output ">>> 3B. 注册 Windows 11 第一层现代右键菜单（无需点开「显示更多选项」）..."
            try {
                # 若便携包未自带预打包的 .msix 且本机有 Windows SDK，则现场自动打包签名
                if (-not (Test-Path $msixPath) -and (Test-Path (Join-Path $manifestDir "AppxManifest.xml"))) {
                    $makeappx = Get-ChildItem "C:\Program Files (x86)\Windows Kits\10\bin\*\x64\makeappx.exe" -ErrorAction SilentlyContinue | Sort-Object FullName -Descending | Select-Object -First 1
                    $signtool = Get-ChildItem "C:\Program Files (x86)\Windows Kits\10\bin\*\x64\signtool.exe" -ErrorAction SilentlyContinue | Sort-Object FullName -Descending | Select-Object -First 1
                    if ($makeappx -and $signtool) {
                        & $makeappx.FullName pack /d $manifestDir /p $msixPath /nv /o | Out-Null
                        $cert = New-SelfSignedCertificate -Type Custom -Subject "CN=FastView" -KeyUsage DigitalSignature -FriendlyName "FastView Local Shell Extension" -CertStoreLocation "Cert:\CurrentUser\My" -TextExtension @("2.5.29.37={text}1.3.6.1.5.5.7.3.3", "2.5.29.19={text}")
                        Export-Certificate -Cert $cert -FilePath $cerPath -Force | Out-Null
                        & $signtool.FullName sign /fd SHA256 /sha1 $cert.Thumbprint $msixPath | Out-Null
                        Remove-Item "Cert:\CurrentUser\My\$($cert.Thumbprint)" -Force -ErrorAction SilentlyContinue
                    }
                }

                if ((Test-Path $msixPath) -and (Test-Path $cerPath)) {
                    # 卸载旧版同名包（避免升级冲突），导入公钥证书至 LocalMachine\TrustedPeople 并注册 Sparse Package
                    Get-AppxPackage -Name "FastView.ShellExt" -ErrorAction SilentlyContinue | Remove-AppxPackage -ErrorAction SilentlyContinue
                    Get-ChildItem "Cert:\LocalMachine\TrustedPeople" -ErrorAction SilentlyContinue | Where-Object { $_.Subject -eq "CN=FastView" } | Remove-Item -Force -ErrorAction SilentlyContinue
                    Import-Certificate -FilePath $cerPath -CertStoreLocation "Cert:\LocalMachine\TrustedPeople" | Out-Null
                    Add-AppxPackage -Path $msixPath -ExternalLocation $PSScriptRoot
                    Write-Output "   ✅ 已启用 Windows 11 第一层右键菜单（右键文件夹/图片/视频/PDF/CAD 直接置顶显示）！"
                } else {
                    Write-Output "   ⚠️ 未找到 fastview_shell.msix / fastview_shell.cer，跳过 Win11 一级右键菜单（经典展开菜单已可用）。"
                }
            } catch {
                Write-Output "   ⚠️ Win11 一级右键菜单注册遇到提示：$($_.Exception.Message)"
            }
        }
    } else {
        Write-Output "   ⚠️ 提示：Windows 缩略图扩展需写入 HKLM 白名单以供系统沙盒 dllhost.exe 安全调用。"
        Write-Output "      如需开启资源管理器 HEIC/WebP/SVG/PDF/CAD 缩略图加速，请右键以【管理员身份运行】本脚本一次（右键菜单与打开方式已完成用户级注册）。"
    }
} else {
    Write-Output "   未检测到 fastview_thumb.dll，跳过资源管理器缩略图扩展注册（不影响主程序使用）。"
}

Write-Output ">>> 4. 更新开始菜单快捷方式（绑定全新 LOGO 图标）..."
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

Write-Output ">>> 5. 通知 Windows 资源管理器立即刷新图标与缩略图缓存 (SHChangeNotify)..."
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
