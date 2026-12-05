# mobile-harness APK 构建脚本（cargo-apk 主管线）
# 用法: powershell -File scripts\build-apk.ps1 [-Release] [-Run]
param(
    [switch]$Release,
    [switch]$Run
)

$ErrorActionPreference = "Stop"

# 与 .cargo/config.toml 相同的 SDK 路径（脚本独立运行时也需要）
$env:ANDROID_HOME     = "D:\Users\JoeAllen\AppData\Local\Android\Sdk"
$env:ANDROID_SDK_ROOT = $env:ANDROID_HOME
$env:NDK_HOME         = "$env:ANDROID_HOME\ndk\28.2.13676358"
$env:ANDROID_NDK_ROOT = $env:NDK_HOME
$env:JAVA_HOME        = "D:\Users\JoeAllen\AppData\Local\Programs\Android Studio\jbr"

Set-Location "$PSScriptRoot\.."

if ($Run) {
    # 构建并部署到已连接设备/模拟器
    if ($Release) { cargo apk run --release -p mobile-harness }
    else          { cargo apk run -p mobile-harness }
} else {
    if ($Release) { cargo apk build --release -p mobile-harness }
    else          { cargo apk build -p mobile-harness }

    Write-Host "`nAPK 产物:"
    Get-ChildItem -Recurse target\debug\apk, target\release\apk -ErrorAction SilentlyContinue |
        Where-Object { $_.Extension -eq ".apk" } | ForEach-Object { Write-Host "  $($_.FullName)" }
}
