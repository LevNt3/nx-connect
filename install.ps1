# Installs or updates the nx-connect command on Windows (verifies SHA256SUMS before extracting).
& {
  $ErrorActionPreference = 'Stop'
  $ProgressPreference = 'SilentlyContinue'  # the progress bar makes downloads very slow in Windows PowerShell
  $base = 'https://github.com/LevNt3/nx-connect/releases/latest/download'
  $tmp = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid())
  New-Item -ItemType Directory $tmp | Out-Null
  try {
    Write-Host 'Downloading nx-connect-windows.zip and SHA256SUMS...'
    Invoke-WebRequest -UseBasicParsing "$base/nx-connect-windows.zip" -OutFile "$tmp/app.zip"
    try {
      Invoke-WebRequest -UseBasicParsing "$base/SHA256SUMS" -OutFile "$tmp/SHA256SUMS"
    } catch {
      throw "SHA256SUMS is missing or unreachable at $base/SHA256SUMS; refusing unverified install."
    }
    $line = (Get-Content "$tmp/SHA256SUMS") | Where-Object { $_ -match '^[0-9a-fA-F]{64}\s+\*?nx-connect-windows\.zip\s*$' } | Select-Object -First 1
    if (-not $line) { throw 'SHA256SUMS does not list a valid SHA-256 for nx-connect-windows.zip.' }
    $expected = ($line -split '\s+')[0].ToLowerInvariant()
    $actual = (Get-FileHash "$tmp/app.zip" -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) { throw "Checksum mismatch for nx-connect-windows.zip (expected $expected, got $actual)." }
    Expand-Archive "$tmp/app.zip" $tmp
    # Windows already looks for commands in this folder.
    Copy-Item "$tmp/nx-connect.exe" "$env:LOCALAPPDATA/Microsoft/WindowsApps/" -Force
  } finally {
    Remove-Item $tmp -Recurse -Force
  }
  Write-Host 'Installed. Run: nx-connect status'
}
