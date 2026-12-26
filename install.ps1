# Installs or updates the nx-connect command on Windows.
& {
  $ErrorActionPreference = 'Stop'
  $ProgressPreference = 'SilentlyContinue'  # the progress bar makes downloads very slow in Windows PowerShell
  $tmp = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid())
  New-Item -ItemType Directory $tmp | Out-Null
  try {
    Write-Host 'Downloading nx-connect-windows.zip...'
    Invoke-WebRequest -UseBasicParsing 'https://github.com/slevyy-dev/nx-connect/releases/latest/download/nx-connect-windows.zip' -OutFile "$tmp/app.zip"
    Expand-Archive "$tmp/app.zip" $tmp
    # Windows already looks for commands in this folder.
    Copy-Item "$tmp/nx-connect.exe" "$env:LOCALAPPDATA/Microsoft/WindowsApps/" -Force
  } finally {
    Remove-Item $tmp -Recurse -Force
  }
  Write-Host 'Installed. Run: nx-connect status'
}
