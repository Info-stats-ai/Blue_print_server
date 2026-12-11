# Installs I, the code editor for teams and their AIs: https://i-ide.dev
#
#   irm https://i-ide.dev/install.ps1 | iex
#
# With a session's code, it also takes you into that session:
#
#   $env:I_JOIN='K7QF3M'; irm https://i-ide.dev/install.ps1 | iex
#
# Downloads I's setup and runs it for your user. No administrator rights.
$ErrorActionPreference = "Stop"
$site = if ($env:I_SITE) { $env:I_SITE } else { "https://i-ide.dev" }
if (-not [Environment]::Is64BitOperatingSystem) {
  Write-Host "I runs on 64-bit Windows 10 and 11."
  return
}
# A code is letters, digits, dots and dashes; anything else is ignored.
$code = if ($env:I_JOIN -match '^[A-Za-z0-9.-]+$') { $env:I_JOIN } else { "" }
$setup = Join-Path $env:TEMP "I-setup.exe"
Write-Host "Downloading I..."
$ProgressPreference = "SilentlyContinue"
Invoke-WebRequest -Uri "$site/download/windows" -OutFile $setup -UseBasicParsing
# Until the Windows setup is out, the link leads back to the download page.
$start = [System.IO.File]::ReadAllBytes($setup) | Select-Object -First 2
if (-not ($start.Count -eq 2 -and $start[0] -eq 0x4D -and $start[1] -eq 0x5A)) {
  Remove-Item $setup -ErrorAction SilentlyContinue
  Write-Host "I for Windows isn't out yet. Leave your email at $site/download and we'll write when it is."
  return
}
Write-Host "Installing I..."
Start-Process -FilePath $setup -ArgumentList "/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART" -Wait
Remove-Item $setup -ErrorAction SilentlyContinue
$app = Join-Path $env:LOCALAPPDATA "Programs\I\I.exe"
if (-not (Test-Path $app)) {
  Write-Host "The setup didn't finish. Tell us at $site/feedback"
  return
}
if ($env:I_NO_OPEN) {
  Write-Host "I is installed."
} elseif ($code) {
  Write-Host "Opening I: sign in once and you're in the session."
  Start-Process -FilePath $app -ArgumentList "i-ide://i-mode/join/$code"
} else {
  Write-Host "Opening I: sign in once and you're set."
  Start-Process -FilePath $app
}
