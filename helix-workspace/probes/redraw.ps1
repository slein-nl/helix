# Run inside each terminal at the same size. A key typed during the burst
# appears on the top line, making input-to-visible latency observable.
param([ValidateRange(1, 100000)][int]$Frames = 5000)

$ErrorActionPreference = 'Stop'
$esc = [char]27
$cols = [Math]::Min(100, [Console]::WindowWidth - 1)
$rows = [Math]::Min(32, [Console]::WindowHeight - 2)
if ($cols -lt 20 -or $rows -lt 4) { throw 'Use a larger terminal window.' }

$pages = foreach ($offset in 0..1) {
    $page = [Text.StringBuilder]::new()
    foreach ($row in 1..$rows) {
        $color = 32 + (($row + $offset) % 6)
        $cell = [string](($row + $offset) % 10)
        [void]$page.Append("`r`n$esc[${color}m" + ($cell * $cols))
    }
    $page.ToString() + "$esc[0m"
}

$key = '-'
[Console]::Write("$esc[?1049h$esc[?25l")
$timer = [Diagnostics.Stopwatch]::StartNew()
try {
    for ($frame = 0; $frame -lt $Frames; $frame++) {
        while ([Console]::KeyAvailable) {
            $key = [Console]::ReadKey($true).Key
        }
        [Console]::Write("$esc[Hframe $frame  key $key$esc[K" + $pages[$frame % 2])
    }
    [Console]::Out.Flush()
} finally {
    $timer.Stop()
    [Console]::Write("$esc[0m$esc[?25h$esc[?1049l")
}
"Completed $Frames redraws at ${cols}x${rows}. Producer elapsed: $($timer.ElapsedMilliseconds) ms. Last key: $key"
