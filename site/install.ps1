# Installs I, the code editor for teams and their AIs: https://i-ide.dev
#
# Sign in at https://i-ide.dev/download and the page gives you your own line,
# with your key in it:
#
#   $env:I_KEY='yourkey'; irm https://i-ide.dev/install.ps1 | iex
#
# Invited to a session? Its link gives you a line with the session's code,
# which also takes you into that session:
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
# Who the download is for: your own key, or the session you were invited to.
$key = if ($env:I_KEY -match '^[A-Za-z0-9]+$') { $env:I_KEY } else { "" }
$ask = if ($key) { "?key=$key" } elseif ($code) { "?join=$code" } else { "" }
$setup = Join-Path $env:TEMP "I-setup.exe"
Write-Host "Downloading I..."
$ProgressPreference = "SilentlyContinue"
try {
  Invoke-WebRequest -Uri "$site/download/windows$ask" -OutFile $setup -UseBasicParsing
} catch {
  Write-Host "The download didn't start. Sign in at $site/download and copy your own install line from there."
  return
}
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
