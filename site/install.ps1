# Installs I, the code editor for teams and their AIs: https://i-ide.dev
#
#   irm https://i-ide.dev/install.ps1 | iex
#
# Downloads I's setup and runs it for your user. No administrator rights.
$ErrorActionPreference = "Stop"
$site = if ($env:I_SITE) { $env:I_SITE } else { "https://i-ide.dev" }
if (-not [Environment]::Is64BitOperatingSystem) {
  Write-Host "I runs on 64-bit Windows 10 and 11."
  return
}
$setup = Join-Path $env:TEMP "I-setup.exe"
Write-Host "Downloading I..."
$ProgressPreference = "SilentlyContinue"
Invoke-WebRequest -Uri "$site/download/windows" -OutFile $setup -UseBasicParsing
Write-Host "Starting the setup..."
Start-Process -FilePath $setup -Wait
Remove-Item $setup -ErrorAction SilentlyContinue
Write-Host "Done. Open I from the Start menu and sign in once."
