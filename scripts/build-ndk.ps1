# cargo-ndk 管线：构建 AVF payload（静态执行器）与 jniLibs 布局的 libmain.so
# 用法: powershell -File scripts\build-ndk.ps1 [-Release]
param(
    [switch]$Release
)

$ErrorActionPreference = "Stop"

$env:ANDROID_HOME     = "D:\Users\JoeAllen\AppData\Local\Android\Sdk"
$env:ANDROID_SDK_ROOT = $env:ANDROID_HOME
$env:NDK_HOME         = "$env:ANDROID_HOME\ndk\28.2.13676358"
$env:ANDROID_NDK_ROOT = $env:NDK_HOME
$env:JAVA_HOME        = "D:\Users\JoeAllen\AppData\Local\Programs\Android Studio\jbr"

Set-Location "$PSScriptRoot\.."

$profile = if ($Release) { "--release" } else { "" }

Write-Host "== [1/2] cargo-ndk 构建 avf-payload（静态 ELF，供 Microdroid VM 执行） =="
# 静态可执行：crt-static + -static；Microdroid 的 binary payload 必须是静态 ELF
$env:RUSTFLAGS = "-C target-feature=+crt-static -C link-arg=-static"

$dstRoot = "crates\app\avf-runtime-libs"
New-Item -ItemType Directory -Force "$dstRoot\arm64-v8a" | Out-Null
New-Item -ItemType Directory -Force "$dstRoot\x86_64-linux-android" | Out-Null

if ($Release) {
    cargo ndk -t arm64-v8a --platform 35 build --profile payload -p rustagent-avf-payload
    if ($LASTEXITCODE -ne 0) { throw "avf-payload(arm64) 构建失败" }
    Copy-Item "target\arm64-linux-android\payload\avf-payload" "$dstRoot\arm64-v8a\libavf_payload.so" -Force
} else {
    cargo ndk -t arm64-v8a --platform 35 build -p rustagent-avf-payload
    if ($LASTEXITCODE -ne 0) { throw "avf-payload(arm64) 构建失败" }
    Copy-Item "target\arm64-linux-android\debug\avf-payload" "$dstRoot\arm64-v8a\libavf_payload.so" -Force
}
# x86_64（模拟器无 AVF，但 cargo-apk 会对所有 build_targets 调 runtime_libs，目录需存在）
cargo ndk -t x86_64 --platform 35 build -p rustagent-avf-payload
if ($LASTEXITCODE -ne 0) { throw "avf-payload(x86_64) 构建失败" }
Copy-Item "target\x86_64-linux-android\debug\avf-payload" "$dstRoot\x86_64-linux-android\libavf_payload.so" -Force
$env:RUSTFLAGS = ""

Write-Host "payload 已复制到 $dstRoot\<abi>\libavf_payload.so"

Write-Host "== [2/2] cargo-ndk 构建 libmain.so（jniLibs 布局，供 Gradle 壳工程） =="
cargo ndk -t arm64-v8a -o jniLibs $profile build -p rustagent
if ($LASTEXITCODE -ne 0) { throw "libmain.so 构建失败" }

Write-Host "`njniLibs:"
Get-ChildItem -Recurse jniLibs -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "  $($_.FullName)" }
