# Offline lifecycle test for install.ps1 using a loopback HttpListener (no internet required).
# Covers: clean install, tampered ZIP refusal, missing SHA256SUMS refusal, prefix-spoofed entry refusal,
# and in-place upgrade with uppercase + binary-mode '*' + CRLF SHA256SUMS.
$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent $PSScriptRoot
$installPs1 = Join-Path $repoRoot 'install.ps1'
$work = Join-Path ([IO.Path]::GetTempPath()) ("nx-ps1-life-" + [guid]::NewGuid())
New-Item -ItemType Directory "$work/dist1","$work/dist2","$work/bad","$work/nosums","$work/spoof","$work/appdata/Microsoft/WindowsApps" | Out-Null
$origLocalAppData = $env:LOCALAPPDATA
$env:LOCALAPPDATA = "$work/appdata"

function Make-Bundle($dir, $content) {
  $st = Join-Path $dir 'stage'
  New-Item -ItemType Directory $st | Out-Null
  [IO.File]::WriteAllText("$st/nx-connect.exe", $content)
  Compress-Archive -Path "$st/nx-connect.exe" -DestinationPath "$dir/nx-connect-windows.zip"
  $h = (Get-FileHash "$dir/nx-connect-windows.zip" -Algorithm SHA256).Hash.ToLowerInvariant()
  [IO.File]::WriteAllText("$dir/SHA256SUMS", "$h  nx-connect-windows.zip`n")
}

Make-Bundle "$work/dist1" 'v1-exe'
Make-Bundle "$work/dist2" 'v2-exe'
$h2 = (Get-FileHash "$work/dist2/nx-connect-windows.zip" -Algorithm SHA256).Hash.ToUpperInvariant()
[IO.File]::WriteAllText("$work/dist2/SHA256SUMS", "$h2 *nx-connect-windows.zip`r`n")
Copy-Item "$work/dist2/nx-connect-windows.zip" "$work/bad/"
[IO.File]::WriteAllText("$work/bad/SHA256SUMS", ('0' * 64) + "  nx-connect-windows.zip`n")
Copy-Item "$work/dist2/nx-connect-windows.zip" "$work/nosums/"
Copy-Item "$work/dist2/nx-connect-windows.zip" "$work/spoof/"
[IO.File]::WriteAllText("$work/spoof/SHA256SUMS", "$h2  evil-nx-connect-windows.zip`n")

$tcp = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
$tcp.Start(); $port = $tcp.LocalEndpoint.Port; $tcp.Stop()
$listener = [System.Net.HttpListener]::new()
$listener.Prefixes.Add("http://127.0.0.1:$port/")
$listener.Start()
$srv = [PowerShell]::Create().AddScript({
  param($l, $root)
  while ($l.IsListening) {
    try { $ctx = $l.GetContext() } catch { break }
    $rel = $ctx.Request.Url.AbsolutePath.TrimStart('/')
    $fp = Join-Path $root $rel
    if (Test-Path $fp -PathType Leaf) {
      $b = [IO.File]::ReadAllBytes($fp)
      $ctx.Response.StatusCode = 200
      $ctx.Response.ContentLength64 = $b.Length
      $ctx.Response.OutputStream.Write($b, 0, $b.Length)
    } else {
      $ctx.Response.StatusCode = 404
    }
    $ctx.Response.Close()
  }
}).AddArgument($listener).AddArgument($work)
$null = $srv.BeginInvoke()

$raw = Get-Content -Raw $installPs1
function Run-Ps1($sub) {
  $script = $raw -replace 'https://github.com/.*/download', "http://127.0.0.1:$port/$sub"
  if ($script -notmatch 'http://127\.0\.0\.1:') { throw 'failed to rewrite install.ps1 URL to loopback' }
  Invoke-Expression $script
}

try {
  Run-Ps1 'dist1'
  $dst = "$env:LOCALAPPDATA/Microsoft/WindowsApps/nx-connect.exe"
  if ((Get-Content -Raw $dst) -ne 'v1-exe') { throw 'clean install mismatch' }

  $threw = $false
  try { Run-Ps1 'bad' } catch { if ($_.Exception.Message -match 'Checksum mismatch') { $threw = $true } }
  if (-not $threw -or (Get-Content -Raw $dst) -ne 'v1-exe') { throw 'tampered ZIP not rejected' }

  $threw = $false
  try { Run-Ps1 'nosums' } catch { if ($_.Exception.Message -match 'SHA256SUMS is missing') { $threw = $true } }
  if (-not $threw -or (Get-Content -Raw $dst) -ne 'v1-exe') { throw 'missing SHA256SUMS not rejected' }

  $threw = $false
  try { Run-Ps1 'spoof' } catch { if ($_.Exception.Message -match 'does not list') { $threw = $true } }
  if (-not $threw -or (Get-Content -Raw $dst) -ne 'v1-exe') { throw 'prefix-spoofed entry not rejected' }

  Run-Ps1 'dist2'
  if ((Get-Content -Raw $dst) -ne 'v2-exe') { throw 'upgrade mismatch' }

  Write-Host 'PASS: install.ps1 offline lifecycle succeeded'
} finally {
  $env:LOCALAPPDATA = $origLocalAppData
  $listener.Stop()
  $srv.Dispose()
  Remove-Item $work -Recurse -Force
}
