# The client runs in a temporary distribution with fake ADB and HTTP commands.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$work = Join-Path ([IO.Path]::GetTempPath()) ("test luna " + [guid]::NewGuid().ToString("N"))
$fixture = Join-Path $work 'local package.yampkg'
$installer = Join-Path $work 'install-yam.ps1'
$events = [Collections.Generic.List[string]]::new()

function Test-Adb {
    $global:LASTEXITCODE = 0
    if ($args[0] -eq 'get-serialno') {
        if ($fault -eq 'ambiguous') { $global:LASTEXITCODE = 1; return }
        return 'fixture'
    }
    if ($args[0] -ne '-s' -or $args[1] -ne 'fixture') { throw 'Wrong ADB device' }
    if ($args[2] -eq 'push') {
        $events.Add('push')
        if ($args[4] -ne '/tmp/luna-yam.ABC123/luna.yampkg' -or
            [IO.File]::ReadAllText($args[3]) -ne 'offline') { throw 'Wrong upload' }
        if ($fault -eq 'push') { $global:LASTEXITCODE = 1 }
        return
    }
    if ($args[2] -ne 'shell') { throw 'Unexpected ADB invocation' }
    $cmd = $args[3]
    if ($cmd -like 'sh -s *') {
        $body = $input -join "`n"
        if ($body -notmatch 'yam=/data/yam/bin/yam-run' -or $body.Contains("`r")) { throw 'Bad device helper' }
    }
    if ($cmd -eq 'sh -s probe 0.2.43') {
        $events.Add('probe')
        if ($fault -eq 'preflight') { $global:LASTEXITCODE = 1; return }
        if ($fault -eq 'repeat') { return 'installed cucumber' }
        if ($fault -eq 'unknown') { return 'ready unknown' }
        return 'ready cucumber'
    }
    if ($cmd -eq 'mktemp -d /tmp/luna-yam.XXXXXX') {
        $events.Add('stage')
        if ($fault -eq 'path') { return '/tmp/luna-yam.abc/..' }
        return '/tmp/luna-yam.ABC123'
    }
    if ($cmd -ceq "sh -s install 0.2.43 cucumber /tmp/luna-yam.ABC123 $fixtureHash") {
        $events.Add('install')
        if ($fault -eq 'install') { $global:LASTEXITCODE = 1; return }
        if ($fault -eq 'unconfirmed') { return 'installed yandexmini_2' }
        return 'YAM output', 'installed cucumber'
    }
    if ($cmd -eq "rm -f '/tmp/luna-yam.ABC123/luna.yampkg' && rmdir '/tmp/luna-yam.ABC123'") {
        $events.Add('cleanup')
        return
    }
    throw "Unexpected ADB shell command: $cmd"
}
function Test-Curl {
    $events.Add('download')
    if ($args[7] -ne 'https://repo.yse.wtf/v2/packages/yam/luna/0.2.43/cucumber.yampkg' -or
        $args[8] -ne '-o') { throw 'Wrong download' }
    $global:LASTEXITCODE = 0
    if ($fault -eq 'timeout') { $global:LASTEXITCODE = 28 }
    $bytes = if ($fault -in 'timeout','corrupt') { 'partial' } else { 'offline' }
    [IO.File]::WriteAllText($args[9], $bytes)
}
Set-Alias -Name adb -Value Test-Adb
Set-Alias -Name curl.exe -Value Test-Curl
function Run-Case($fault, $message, $expected, $options) {
    $events.Clear()
    $failure = ''
    try { & $installer @options 6>$null } catch { $failure = $_.Exception.Message }
    if (($failure -and !$message) -or ($message -and !$failure.Contains($message)) -or
        ($events -join ' ') -ne $expected) {
        throw "${fault}: error=[$failure] events=[$events]"
    }
    Write-Output "ok $fault"
}
try {
    New-Item -ItemType Directory -Path "$work/tools" -Force | Out-Null
    Copy-Item "$root/install-yam.ps1" $installer
    Copy-Item "$root/tools/install-yam-device.sh" "$work/tools/"
    [IO.File]::WriteAllText($fixture, 'offline')
    $fixtureHash = (Get-FileHash -LiteralPath $fixture -Algorithm SHA256).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText("$work/tools/luna-yam.sha256",
        "$fixtureHash  0.2.43/cucumber.yampkg`n$fixtureHash  0.2.43/yandexmini_2.yampkg`n")
    $localOpts = @{ Serial = 'fixture'; AllowLan = $true; Package = $fixture; Platform = 'cucumber' }
    $online = @{ Serial = ''; AllowLan = $true }
    $all = 'probe stage push install cleanup'
    Run-Case ambiguous 'Select' '' $online
    Run-Case preflight 'installer failed' 'probe' $localOpts
    Run-Case unknown 'No unique pinned' 'probe' $online
    Run-Case mismatch 'YAM uses cucumber' 'probe' @{ Platform = 'yandexmini_2'; Serial = 'fixture' }
    Run-Case consent 'confirm with -AllowLan' 'probe' @{ Serial = 'fixture' }
    Run-Case timeout 'Download failed' 'probe download' $online
    Run-Case corrupt 'SHA-256 mismatch' 'probe download' $online
    Run-Case path 'Invalid staging' 'probe stage' $localOpts
    Run-Case push 'adb push failed' 'probe stage push cleanup' $localOpts
    Run-Case install 'installer failed' $all $localOpts
    Run-Case unconfirmed 'did not confirm' $all $localOpts
    Run-Case online '' 'probe download stage push install cleanup' $online
    Run-Case local '' $all $localOpts
    Run-Case repeat '' 'probe' $online
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}
