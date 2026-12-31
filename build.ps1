# Builds build\Takelo.exe. Needs Rust (https://rustup.rs), nothing else.
#   .\build.ps1          build the program
#   .\build.ps1 -Test    run the tests as well
#   .\build.ps1 -Real    also record the real screen for a few seconds and check the files with ffmpeg
param([switch]$Test, [switch]$Real)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
# Rust notes folder names for error messages. Replace the personal part, so nobody's user name is in the program.
$env:CARGO_ENCODED_RUSTFLAGS = @('-C', 'target-feature=+crt-static', "--remap-path-prefix=$env:USERPROFILE=~") -join [char]0x1F
cargo build --release
$env:CARGO_ENCODED_RUSTFLAGS = $null
if ($LASTEXITCODE) { throw 'Build failed.' }
New-Item -ItemType Directory -Force build | Out-Null
Copy-Item target\release\takelo.exe build\Takelo.exe
Write-Host "Built build\Takelo.exe ($([math]::Round((Get-Item build\Takelo.exe).Length / 1KB)) KB)"
if ($Test -or $Real) {
    cargo test --profile quick
    if ($LASTEXITCODE) { throw 'A test failed.' }
}
if ($Real) {
    # One after the other: they measure how many pictures get lost.
    cargo test --profile quick -- --ignored --nocapture --test-threads=1
    if ($LASTEXITCODE) { throw 'A test with the real screen failed.' }
}
