# Assembles the Windows distribution of shill:
#
#   <Out>\shill\bash.exe, sh.exe      the shell (coreutils built in); Scoop/winget aliases shill
#   <Out>\shill\tools\*.exe           native busybox-w32 + GNU tools + rg + jq
#   <Out>\shill\SETUP.txt             how to point agent harnesses at it
#   <Out>\shill-windows-x64.zip
#
# Usage:
#   pwsh scripts/package-windows.ps1 -Release target\release -Out dist -Busybox busybox.exe -GnuTools gnu [-Ripgrep rg.exe]
#   pwsh scripts/package-windows.ps1 -Release target\release -Out dist -ToolsDir <existing-tools-dir>
param(
    [Parameter(Mandatory)] [string] $Release,
    [Parameter(Mandatory)] [string] $Out,
    [string] $Busybox,
    [string] $GnuTools,
    [string] $Ripgrep,
    [string] $ToolsDir
)
$ErrorActionPreference = 'Stop'

$Applets = @(
    'grep', 'egrep', 'fgrep', 'sed', 'awk', 'find', 'xargs', 'diff', 'patch',
    'which', 'timeout', 'hexdump', 'xxd', 'strings', 'bc', 'iconv',
    'dos2unix', 'unix2dos', 'unzip', 'gzip', 'gunzip', 'zcat', 'bzip2', 'xz', 'unxz', 'stat'
)
$Applets += @(
    'rm', 'cp', 'mv', 'mkdir', 'rmdir', 'ln', 'touch', 'cat', 'head', 'tail', 'wc',
    'sort', 'uniq', 'cut', 'tr', 'tee', 'ls', 'echo', 'printf', 'test', 'true', 'false',
    'basename', 'dirname', 'env', 'seq', 'sleep', 'date', 'md5sum', 'sha256sum', 'realpath'
)

$dist = Join-Path $Out 'shill'
$tools = Join-Path $dist 'tools'
if (Test-Path $dist) { Remove-Item -Recurse -Force $dist }
New-Item -ItemType Directory -Force $tools | Out-Null

Copy-Item (Join-Path $Release 'bash.exe') $dist
Copy-Item (Join-Path $Release 'bash.exe') (Join-Path $dist 'sh.exe')

if ($ToolsDir) {
    Copy-Item (Join-Path (Resolve-Path $ToolsDir).Path '*') $tools -Force
} else {
    if (-not $Busybox -or -not $GnuTools) {
        throw "Provide either -ToolsDir or both -Busybox and -GnuTools"
    }
    $busybox = (Resolve-Path $Busybox).Path
    foreach ($applet in $Applets) {
        Copy-Item $busybox (Join-Path $tools "$applet.exe")
    }
    foreach ($tool in 'grep', 'sed', 'diff', 'cmp', 'diff3', 'sdiff', 'make') {
        Copy-Item (Join-Path $GnuTools "$tool.exe") (Join-Path $tools "$tool.exe") -Force
    }
    if (Test-Path (Join-Path $GnuTools 'jq.exe')) {
        Copy-Item (Join-Path $GnuTools 'jq.exe') (Join-Path $tools 'jq.exe')
    }
    if (-not $Ripgrep -and (Test-Path (Join-Path $GnuTools 'rg.exe'))) { $Ripgrep = Join-Path $GnuTools 'rg.exe' }
    if ($Ripgrep) {
        Copy-Item $Ripgrep (Join-Path $tools 'rg.exe')
        Set-Content -Encoding ascii (Join-Path $tools 'ripgreprc') '--path-separator=/'
    }
}

@"
shill: an agent-first Bash runtime for native Windows (fork of sill)
====================================================================

bash.exe   the shell (sh.exe is the same program; --mcp runs the MCP server;
           --hook pre-invocation|stop runs Antigravity lifecycle hooks)
tools\     GNU grep and sed, ripgrep (rg), jq, plus awk, xargs, diff, which, ... (busybox-w32).
           shill puts this directory first on PATH; set SHILL_NO_TOOLS=1 to stop it.

MCP tools:
  bash        run command (auto-backgrounds after wait_ms instead of killing)
  bash_wait   wait for any/all background jobs without polling (+ progress heartbeats)
  bash_output read incremental output from a background job
  bash_kill   stop a background job and its process tree
"@ | Set-Content -Encoding utf8 (Join-Path $dist 'SETUP.txt')

$zip = Join-Path $Out 'shill-windows-x64.zip'
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path $dist -DestinationPath $zip
Get-ChildItem -Recurse $dist | Measure-Object -Sum Length | ForEach-Object { "dist: $($_.Count) files, $([math]::Round($_.Sum / 1MB, 1)) MB" }
