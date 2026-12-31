# Windows PowerShell 5.1 / PowerShell 7. Run from the Luna source distribution.
[CmdletBinding()]
param(
    [string]$Serial = $env:ADB_SERIAL,
    [string]$Platform,
    [ValidateNotNullOrEmpty()][string]$Package,
    [switch]$AllowLan
)
$ErrorActionPreference = 'Stop'
$helper = [IO.File]::ReadAllText("$PSScriptRoot/tools/install-yam-device.sh").Replace("`r`n", "`n")
$pins = Get-Content -LiteralPath "$PSScriptRoot/tools/luna-yam.sha256"
if ($pins[0] -cnotmatch '^[0-9a-f]{64}  ([0-9]+\.[0-9]+\.[0-9]+)/') { throw 'Invalid package version' }
$version = $Matches[1]
if (!$Serial) {
    $Serial = & adb get-serialno
    if ($LASTEXITCODE -ne 0 -or !$Serial -or $Serial -eq 'unknown') { throw 'Select one station with -Serial' }
}
function Invoke-YamStep([string]$Command) {
    $lines = $helper | & adb -s $Serial shell "sh -s $Command"
    if ($LASTEXITCODE -ne 0) { throw 'YAM installer failed' }
    return ($lines -join "`n").Trim()
}
$probe = Invoke-YamStep "probe $version"
if ($probe -cnotmatch '^(installed|ready) ([a-z0-9_]+)$') { throw 'Unexpected YAM preflight response' }
$target = $Matches[2]
if ($Platform -and $Platform -cne $target) { throw "Expected $Platform, YAM uses $target" }
$path = "$version/$target.yampkg"
$rows = @($pins | Where-Object { $_ -cmatch ("^[0-9a-f]{64}  " + [regex]::Escape($path) + '$') })
if ($rows.Count -ne 1) { throw "No unique pinned yam/luna for $target" }
$hash = $rows[0].Substring(0,64)
if ($probe -ceq "installed $target") {
    Write-Host "yam/luna $version ($target) already installed"
    return
}
Write-Host "Station ${Serial}: yam/luna $version ($target)"
if (!$AllowLan) { throw 'The package exposes Luna on 0.0.0.0:8099; confirm with -AllowLan' }

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("luna-yam-" + [guid]::NewGuid().ToString("N"))
$file = Join-Path $tmp 'luna.yampkg'
$stage = $null
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    if ($Package) {
        if (!(Test-Path -LiteralPath $Package -PathType Leaf)) { throw "Local package not found: $Package" }
        Copy-Item -LiteralPath $Package -Destination $file
    } else {
        $url = "https://repo.yse.wtf/v2/packages/yam/luna/$path"
        & curl.exe -fsSL --proto '=https' --max-time 120 --max-filesize 16777216 $url -o $file
        if ($LASTEXITCODE -ne 0) { throw "Download failed; retry with -Package FILE ($path)" }
    }
    if ((Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -ne $hash) { throw "SHA-256 mismatch: expected $path" }
    $dir = & adb -s $Serial shell 'mktemp -d /tmp/luna-yam.XXXXXX'
    if ($LASTEXITCODE -ne 0 -or $dir -isnot [string] -or $dir -cnotmatch '^/tmp/luna-yam\.[a-zA-Z0-9]{6}$') {
        throw 'Invalid staging path'
    }
    $stage = $dir
    & adb -s $Serial push $file "$stage/luna.yampkg"
    if ($LASTEXITCODE -ne 0) { throw 'adb push failed' }
    $result = Invoke-YamStep "install $version $target $stage $hash"
    if (($result -split "`n")[-1] -cne "installed $target") { throw 'YAM did not confirm registration' }
    Write-Host "Registered yam/luna $version ($target)"
} finally {
    if ($stage) {
        & adb -s $Serial shell "rm -f '$stage/luna.yampkg' && rmdir '$stage'"
        if ($LASTEXITCODE -ne 0) { Write-Warning "Check temporary directory $stage on the station" }
    }
    Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
