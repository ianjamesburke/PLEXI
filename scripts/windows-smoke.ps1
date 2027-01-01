# Prove the terminal core on a real Windows machine, one named step at a time.
#
# Usage (PowerShell 7): pwsh scripts/windows-smoke.ps1 -Step host -Binary <plexi.exe>
# Steps, in order: host, shell, typing, split, quit, restart, moved,
# keys, shells, screenshot, cleanup.
# Each step leaves what the next one needs in <Evidence>/state.json. Every step
# prints the real CLI output and exits 1 on the first claim it cannot prove.
#
# A cargo-built binary refuses to run without a throwaway profile, so everything
# goes through `--profile winsmoke`; the account's real profile is never touched.
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('host', 'shell', 'typing', 'split', 'quit', 'restart', 'moved', 'keys', 'shells', 'screenshot', 'cleanup')]
    [string]$Step,
    [Parameter(Mandatory)][string]$Binary,
    [string]$Evidence = (Join-Path ([IO.Path]::GetTempPath()) 'plexi-windows-smoke')
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3
if ($PSVersionTable.PSVersion.Major -lt 7) { throw 'Run this script with PowerShell 7 (pwsh).' }

$Binary = (Resolve-Path -LiteralPath $Binary).Path
New-Item -ItemType Directory -Force $Evidence | Out-Null
$statePath = Join-Path $Evidence 'state.json'
$profileArgs = @('--profile', 'winsmoke')
$profileDir = Join-Path $HOME '.plexi-winsmoke'
# Short on purpose: a hosted runner's screen leaves a pane under 50 columns, and
# a prompt that wraps is hard to recognise.
$workRoot = Join-Path ([IO.Path]::GetPathRoot($Evidence)) 'smoke'
# Names of anything a pane may start. conhost/OpenConsole serve the ConPTY.
$shellNames = @('pwsh.exe', 'powershell.exe', 'cmd.exe', 'conhost.exe', 'OpenConsole.exe')

$state = @{}
if (Test-Path -LiteralPath $statePath) {
    $state = Get-Content -Raw -LiteralPath $statePath | ConvertFrom-Json -AsHashtable
}
function Save-State { $state | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $statePath }

function Log([string]$Message) {
    $line = '{0:HH:mm:ss.fff} [{1}] {2}' -f (Get-Date), $Step, $Message
    Write-Host $line
    Add-Content -LiteralPath (Join-Path $Evidence 'smoke.log') -Value $line
}
function Assert([bool]$Condition, [string]$Claim) {
    if (-not $Condition) { throw "NOT PROVEN: $Claim" }
    Log "PROVEN: $Claim"
}

# --- running plexi.exe -------------------------------------------------------
# Process exit and pipe EOF are separate events: a host that inherited the
# pipes would hold them open, and that must fail here, not hang the run.
function Invoke-Plexi([string[]]$Arguments, [int]$TimeoutSecs = 40, [switch]$AllowFailure, [switch]$Quiet) {
    $info = [Diagnostics.ProcessStartInfo]::new($Binary)
    foreach ($argument in $profileArgs + $Arguments) { $info.ArgumentList.Add($argument) }
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.StandardOutputEncoding = [Text.UTF8Encoding]::new($false)
    foreach ($key in @($info.Environment.Keys)) {
        if ($key -like 'PLEXI_*') { $null = $info.Environment.Remove($key) }
    }
    # Without it `pane new` takes the spawn queue, as if no host were running.
    if ($state['socket']) { $info.Environment['PLEXI_SOCKET'] = $state['socket'] }
    $process = [Diagnostics.Process]::Start($info)
    $out = $process.StandardOutput.ReadToEndAsync()
    $err = $process.StandardError.ReadToEndAsync()
    $label = "plexi $($Arguments -join ' ')"
    if (-not $process.WaitForExit($TimeoutSecs * 1000)) {
        $process.Kill()
        throw "$label did not exit within ${TimeoutSecs}s"
    }
    if (-not [Threading.Tasks.Task]::WaitAll(@($out, $err), 5000)) {
        throw "$label exited, but something still holds its output pipes"
    }
    $result = [pscustomobject]@{ Code = $process.ExitCode; Out = $out.Result; Err = $err.Result }
    if (-not $Quiet -or $result.Code -ne 0) {
        Log "`$ $label  -> exit $($result.Code)"
        foreach ($text in @($result.Out, $result.Err)) {
            if ($text.Trim()) { Log ($text.TrimEnd() -replace '(?m)^', '    ') }
        }
    }
    if ($result.Code -ne 0 -and -not $AllowFailure) { throw "$label failed with exit $($result.Code)" }
    return $result
}
function Get-HostStatus {
    $reply = Invoke-Plexi @('host', 'status', '--json') -Quiet
    return $reply.Out | ConvertFrom-Json
}
function Get-Panes {
    $reply = Invoke-Plexi @('pane', 'list', '--json') -Quiet
    return @($reply.Out | ConvertFrom-Json)
}
function Format-Panes($Panes) {
    return @($Panes | ForEach-Object { "{id=$($_.id) name=$($_.name) cwd=$($_.cwd)}" }) -join ' '
}
# The one place that reads a pane's text.
function Read-Pane([string]$Pane, [int]$Lines = 60) {
    $reply = Invoke-Plexi @('pane', 'capture', $Pane, '--lines', "$Lines") -Quiet
    return @($reply.Out -split "`r?`n")
}
# Where each pane sits, by name. Pane ids are not part of the layout.
function Get-Layout {
    $layout = (Invoke-Plexi @('pane', 'layout') -Quiet).Out | ConvertFrom-Json
    $names = @{}
    foreach ($pane in Get-Panes) { $names["$($pane.id)"] = if ($pane.name -like 'smoke-*') { $pane.name } else { 'first' } }
    return (@(foreach ($pane in $layout.panes) {
        $place = if ($pane.bounds) { (@($pane.bounds.min) + @($pane.bounds.max) | ForEach-Object { [Math]::Round($_) }) -join ',' } else { 'hidden' }
        "$($names["$($pane.pane_id)"])[$place]"
    }) | Sort-Object) -join ' '
}
function New-Pane([string[]]$Arguments) {
    $reply = Invoke-Plexi (@('pane', 'new') + $Arguments)
    $id = ($reply.Out.Trim() -split "`r?`n")[-1].Trim()
    Assert ($id -match '^\d+$') "pane new returned a pane id ($id)"
    return $id
}

# Type a command, press Enter, and wait for a whole output line that matches.
# Every caller's command computes its answer, so the pattern can never match the
# echoed input: `"v:" + 6*7` is typed, `v:42` is what the shell must print.
function Ask-Pane([string]$Pane, [string]$Command, [string]$Pattern, [int]$TimeoutSecs = 20) {
    if ($Command -match $Pattern) { throw "bad probe: $Pattern matches its own input" }
    $null = Invoke-Plexi @('pane', 'send', $Pane, "$Command`r")
    $deadline = (Get-Date).AddSeconds($TimeoutSecs)
    do {
        Start-Sleep -Milliseconds 300
        $lines = Read-Pane $Pane
        $hit = $lines | Where-Object { $_.Trim() -match "^(?:$Pattern)$" } | Select-Object -Last 1
        if ($hit) {
            Log "pane $Pane answered: $($hit.Trim())"
            return $hit.Trim()
        }
    } while ((Get-Date) -lt $deadline)
    Log "pane $Pane shows:`n$(($lines | ForEach-Object { "    | $_" }) -join "`n")"
    throw "NOT PROVEN: pane $Pane never printed a line matching $Pattern"
}
# PowerShell takes seconds to start on a busy runner; typing before it owns the
# console would test the race, not the terminal. Wait for a prompt.
function Wait-Prompt([string]$Pane, [int]$TimeoutSecs = 30, [string]$Prompt = '^PS .*>\s*$') {
    $deadline = (Get-Date).AddSeconds($TimeoutSecs)
    do {
        $lines = Read-Pane $Pane
        # A narrow pane wraps its prompt over two or three rows.
        $rows = @($lines | Where-Object { $_.Trim() } | Select-Object -Last 3)
        if (@(1..3 | Where-Object { (($rows | Select-Object -Last $_) -join '') -match $Prompt }).Count) {
            Log "pane $Pane shows:`n$(($lines | Where-Object { $_.Trim() } | ForEach-Object { "    | $_" }) -join "`n")"
            return
        }
        Start-Sleep -Milliseconds 500
    } while ((Get-Date) -lt $deadline)
    Log "pane $Pane shows:`n$(($lines | ForEach-Object { "    | $_" }) -join "`n")"
    throw "NOT PROVEN: pane $Pane never showed a prompt matching $Prompt"
}
function New-Marker { return -join ((97..122) | Get-Random -Count 6 | ForEach-Object { [char]$_ }) }
function Get-ShellPid([string]$Pane) {
    $tag = New-Marker
    $answer = Ask-Pane $Pane "`"$tag`:`" + `$PID" "$tag`:\d+"
    return [int]($answer -split ':')[1]
}
function Get-Cwd([string]$Pane) {
    $tag = New-Marker
    $answer = Ask-Pane $Pane "`"$tag`:`" + (Split-Path -Leaf (Get-Location).Path)" "$tag`:[\w .-]+"
    return ($answer -split ':', 2)[1]
}

# --- processes ---------------------------------------------------------------
function Get-AllProcesses {
    return @(Get-CimInstance Win32_Process | Select-Object ProcessId, ParentProcessId, Name,
        @{ n = 'Born'; e = { if ($_.CreationDate) { $_.CreationDate.ToUniversalTime().ToString('o') } } }, CommandLine)
}
function Format-Process($Process) { return "$($Process.Name) pid=$($Process.ProcessId) parent=$($Process.ParentProcessId)" }
function Get-Descendants([int]$Root, $All) {
    $found = @(); $next = @($Root)
    $seen = [Collections.Generic.HashSet[int]]::new([int[]]@($Root))
    while ($next.Count) {
        $children = @($All | Where-Object { $_.ParentProcessId -in $next -and $seen.Add($_.ProcessId) })
        $found += $children
        $next = @($children | ForEach-Object { $_.ProcessId })
    }
    return $found
}
function Log-Tree([string]$When) {
    $tree = @(Get-Descendants $state['hostPid'] (Get-AllProcesses))
    Log "host $($state['hostPid']) process tree $When`:"
    foreach ($process in $tree) { Log "    $(Format-Process $process)" }
    return $tree
}
# A pid alone can be reused, so a process is its pid plus its start time.
function Get-Survivors($Tracked) {
    $now = @(Get-AllProcesses)
    return @(foreach ($old in $Tracked) {
        $now | Where-Object { $_.ProcessId -eq $old.ProcessId -and $_.Born -eq $old.Born }
    })
}
function Wait-Gone($Tracked, [int]$TimeoutSecs = 15) {
    $deadline = (Get-Date).AddSeconds($TimeoutSecs)
    do {
        $left = @(Get-Survivors $Tracked)
        if (-not $left.Count) { return @() }
        Start-Sleep -Milliseconds 250
    } while ((Get-Date) -lt $deadline)
    return $left
}

function Start-PlexiHost {
    $started = Get-Date
    $reply = Invoke-Plexi @('host', 'start', '--timeout-secs', '30') -TimeoutSecs 45 -AllowFailure
    $status = Get-HostStatus
    Log "host status: ready=$($status.ready) pid=$($status.pid) panes=$($status.pane_count) endpoint=$($status.socket)"
    Assert ($reply.Code -eq 0) 'host start exited 0'
    Assert ($status.ready -eq $true) "host reports ready=true after $([int]((Get-Date) - $started).TotalSeconds)s"
    $running = Get-Process -Id $status.pid
    Assert ($running.Path -eq $Binary) "ready pid $($status.pid) is a live process of the binary under test"
    $state['socket'] = $status.socket
    $state['hostPid'] = [int]$status.pid
    Save-State
}
function Save-Screenshots([string]$Name) {
    $shots = Join-Path $Evidence 'screenshots'
    New-Item -ItemType Directory -Force $shots | Out-Null
    # What the host rendered.
    $png = Join-Path $shots "$Name-host.png"
    $null = Invoke-Plexi @('host', 'screenshot', '--output', $png)
    # What the desktop shows, so the picture does not rest on the host's word.
    Add-Type -AssemblyName System.Windows.Forms, System.Drawing
    $bounds = [Windows.Forms.SystemInformation]::VirtualScreen
    $bitmap = [Drawing.Bitmap]::new($bounds.Width, $bounds.Height)
    $graphics = [Drawing.Graphics]::FromImage($bitmap)
    try {
        $graphics.CopyFromScreen($bounds.Location, [Drawing.Point]::Empty, $bounds.Size)
        $bitmap.Save((Join-Path $shots "$Name-desktop.png"))
        Log "desktop capture $($bounds.Width)x$($bounds.Height)"
    } catch { Log "desktop capture unavailable: $($_.Exception.Message)" }
    finally { $graphics.Dispose(); $bitmap.Dispose() }
    # A picture of nothing is not proof: count the distinct colours in it.
    $image = [Drawing.Bitmap]::new($png)
    try {
        $colours = [Collections.Generic.HashSet[int]]::new()
        for ($y = 0; $y -lt $image.Height; $y += 3) {
            for ($x = 0; $x -lt $image.Width; $x += 3) { $null = $colours.Add($image.GetPixel($x, $y).ToArgb()) }
        }
        Log "host capture $($image.Width)x$($image.Height), $($colours.Count) colours sampled"
        Assert ($colours.Count -gt 8) 'the host screenshot is not blank'
    } finally { $image.Dispose() }
}

# --- steps -------------------------------------------------------------------
function Step-Host {
    Assert (-not (Test-Path -LiteralPath $profileDir)) 'the test profile starts empty'
    Assert (-not (Get-Process -Name ([IO.Path]::GetFileNameWithoutExtension($Binary)) -ErrorAction Ignore)) 'no Plexi was running before the test'
    foreach ($adapter in Get-CimInstance Win32_VideoController) { Log "display adapter: $($adapter.Name) driver=$($adapter.DriverVersion)" }
    Log "WGPU_BACKEND=$env:WGPU_BACKEND"
    $version = Invoke-Plexi @('--version')
    Assert ("$($version.Out)$($version.Err)" -match '\d+\.\d+\.\d+') 'plexi.exe runs and prints its version'
    foreach ($name in 'dir-one', 'dir-two', 'dir-moved') {
        New-Item -ItemType Directory -Force (Join-Path $workRoot $name) | Out-Null
    }
    $state['baseline'] = @(Get-AllProcesses | Where-Object { $_.Name -in $shellNames })
    Save-State
    Start-PlexiHost
}
function Step-Shell {
    $before = @(Get-Panes)
    Log "panes at first launch: $(Format-Panes $before)"
    $state['one'] = New-Pane @('--name', 'smoke-one', '--cwd', (Join-Path $workRoot 'dir-one'))
    Save-State
    Wait-Prompt $state['one']
    $null = Ask-Pane $state['one'] '$PSVersionTable.PSVersion' '\d+\s+\d+\s+\d+.*'
    $version = Ask-Pane $state['one'] '"version:" + $PSVersionTable.PSVersion' 'version:\d+\.\d+\.\d+.*'
    $shellPid = Get-ShellPid $state['one']
    $tree = @(Log-Tree 'with one shell')
    Assert ($shellPid -in $tree.ProcessId) "the shell that answered (pid $shellPid, $version) is a child of the Plexi host"
}
function Step-Typing {
    $tag = New-Marker
    $answer = Ask-Pane $state['one'] "`"$tag-`" + (6*7) + `"-done`"" "$tag-42-done"
    Assert ($answer -ceq "$tag-42-done") 'a typed command ran and its computed output came back'
}
function Step-Split {
    $one = $state['one']
    $two = New-Pane @('--from', $one, '--down', '--name', 'smoke-two', '--cwd', (Join-Path $workRoot 'dir-two'))
    Wait-Prompt $two
    $pidOne = Get-ShellPid $one
    $pidTwo = Get-ShellPid $two
    Assert ($pidOne -ne $pidTwo) "the panes run different shells ($pidOne and $pidTwo)"
    # A variable set in one shell must be absent from the other.
    $a = New-Marker; $b = New-Marker
    $null = Ask-Pane $one "`$smoke = '$a'; `"set:`" + `$smoke" "set:$a"
    $null = Ask-Pane $two "`"other:[`" + `$smoke + `"]`"; `$smoke = '$b'" 'other:\[\]'
    $null = Ask-Pane $one '"still:" + $smoke' "still:$a"
    $null = Ask-Pane $two '"still:" + $smoke' "still:$b"
    Assert (-not ((Read-Pane $one) -match $b) -and -not ((Read-Pane $two) -match $a)) 'neither pane shows the other pane''s text'
    Save-Screenshots 'split'

    $before = @(Log-Tree 'before closing one pane')
    $null = Invoke-Plexi @('pane', 'close', $two)
    $deadline = (Get-Date).AddSeconds(10)
    while (($two -in @(Get-Panes | ForEach-Object { "$($_.id)" })) -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 200 }
    Assert ($two -notin @(Get-Panes | ForEach-Object { "$($_.id)" })) "pane $two left the pane list"
    $null = Ask-Pane $one '"alive:" + $smoke + (40+2)' "alive:${a}42"
    Assert (-not @(Wait-Gone @($before | Where-Object ProcessId -eq $pidTwo)).Count) "the closed pane's shell (pid $pidTwo) is gone"
    $after = @(Log-Tree 'after closing one pane')
    $consoles = { param($tree) @($tree | Where-Object { $_.Name -in 'conhost.exe', 'OpenConsole.exe' }).Count }
    Assert ((& $consoles $after) -lt (& $consoles $before)) "the closed pane's console host is gone ($(& $consoles $before) -> $(& $consoles $after))"
}
function Step-Quit {
    # Leave a layout worth restoring: a second pane below, and a moved shell.
    $one = $state['one']
    $two = New-Pane @('--from', $one, '--down', '--name', 'smoke-two', '--cwd', (Join-Path $workRoot 'dir-two'))
    $state['two'] = $two
    Wait-Prompt $two
    $state['cwdOne'] = Get-Cwd $one
    $state['cwdTwo'] = Get-Cwd $two
    Assert ($state['cwdOne'] -eq 'dir-one' -and $state['cwdTwo'] -eq 'dir-two') 'each shell is in the directory its pane asked for'
    # A third shell then moves, as people's shells do.
    $moved = New-Pane @('--from', $two, '--down', '--name', 'smoke-moved', '--cwd', (Join-Path $workRoot 'dir-two'))
    Wait-Prompt $moved
    $null = Ask-Pane $moved "Set-Location '$(Join-Path $workRoot 'dir-moved')'; `"moved:`" + `$?" 'moved:True'
    Assert ((Get-Cwd $moved) -eq 'dir-moved') 'the third shell moved to another directory'
    $state['panes'] = @(Get-Panes)
    Log "panes before quit: $(Format-Panes $state['panes'])"
    $state['layout'] = Get-Layout
    Save-State
    $all = @(Get-AllProcesses)
    $tracked = @(Log-Tree 'before quit') + @($all | Where-Object ProcessId -eq $state['hostPid'])
    Assert (@($tracked | Where-Object Name -in $shellNames).Count -ge 2) 'there are live shells to clean up'

    $reply = Invoke-Plexi @('host', 'stop') -AllowFailure
    $left = @(Wait-Gone $tracked)
    foreach ($process in $left) { Log "STILL RUNNING: $(Format-Process $process)" }
    Assert ($reply.Code -eq 0) 'host stop reported a clean exit'
    Assert (-not @($left | Where-Object ProcessId -eq $state['hostPid']).Count) 'the host process is gone'
    Assert (-not $left.Count) "all $($tracked.Count) processes the host owned are gone"
    # Anything the tree walk missed: new since the test began, with a dead parent.
    $now = @(Get-AllProcesses)
    $known = @($state['baseline'] | ForEach-Object { $_.ProcessId })
    $orphans = @($now | Where-Object { $_.Name -in $shellNames -and $_.ProcessId -notin $known -and $_.ParentProcessId -notin $now.ProcessId })
    foreach ($process in $orphans) { Log "ORPHAN: $(Format-Process $process)" }
    Assert (-not $orphans.Count) 'no orphan shell, conhost or OpenConsole on the machine'
}
function Step-Restart {
    Assert ((Get-HostStatus).ready -ne $true) 'no host is running before the restart'
    Start-PlexiHost
    $panes = @(Get-Panes)
    Log "panes after restart: $(Format-Panes $panes)"
    $layout = Get-Layout
    $names = { param($list) (@($list | ForEach-Object { "$($_.name)" }) | Sort-Object) -join ',' }
    Assert ($panes.Count -eq $state['panes'].Count) "the same number of panes came back ($($panes.Count))"
    Assert ((& $names $panes) -eq (& $names $state['panes'])) "the same pane names came back ($(& $names $panes))"
    $found = @{}
    foreach ($key in 'one', 'two', 'moved') {
        $pane = @($panes | Where-Object { "$($_.name)" -eq "smoke-$key" })
        Assert ($pane.Count -eq 1) "pane smoke-$key came back"
        $state[$key] = "$($pane[0].id)"
        Wait-Prompt $state[$key]
        $found[$key] = Get-Cwd $state[$key]
    }
    Save-State
    Log "layout before: $($state['layout'])"
    Log "layout after:  $layout"
    Assert ($layout -eq $state['layout']) 'the splits and their sizes came back'
    Log "working directories: one=$($found['one']) two=$($found['two']) moved=$($found['moved'])"
    Assert ($found['one'] -eq $state['cwdOne']) "smoke-one is back in $($state['cwdOne'])"
    Assert ($found['two'] -eq $state['cwdTwo']) "smoke-two is back in $($state['cwdTwo'])"
}
# Apart from Step-Restart, which covers the directories panes were opened in.
function Step-Moved {
    Assert ((Get-Cwd $state['moved']) -eq 'dir-moved') 'a shell that changed directory is back where it was'
}
# Keys through Windows itself, as a keyboard sends them, not through the CLI.
function Step-Keys {
    Add-Type -AssemblyName System.Windows.Forms
    Add-Type -Namespace Smoke -Name User32 -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr window);
[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
[DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr window, int command);
[DllImport("user32.dll")] public static extern void keybd_event(byte key, byte scan, uint flags, UIntPtr extra);
'@
    $one = $state['one']
    $null = Invoke-Plexi @('pane', 'focus', $one)
    $window = (Get-Process -Id $state['hostPid']).MainWindowHandle
    Assert ($window -ne [IntPtr]::Zero) 'the host has a window'
    # Windows lets a process take the foreground only after input; Alt counts.
    [Smoke.User32]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
    [Smoke.User32]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
    $null = [Smoke.User32]::SetForegroundWindow($window)
    Start-Sleep -Seconds 1
    $owner = ((Invoke-Plexi @('pane', 'layout') -Quiet).Out | ConvertFrom-Json).input_owner
    Log "input owner: $($owner | ConvertTo-Json -Compress)"
    Assert ($owner.kind -ne 'os_unfocused') 'the window has the keyboard'

    function Wait-Line([string]$Pane, [string]$Pattern, [string]$Claim) {
        $deadline = (Get-Date).AddSeconds(15)
        do {
            Start-Sleep -Milliseconds 300
            $hit = @(Read-Pane $Pane | Where-Object { $_.Trim() -match "^(?:$Pattern)$" })
        } while (-not $hit.Count -and (Get-Date) -lt $deadline)
        if (-not $hit.Count) { Log "pane $Pane shows:`n$((Read-Pane $Pane | Where-Object { $_.Trim() }) -join "`n")" }
        Assert ([bool]$hit.Count) $Claim
    }
    $tag = New-Marker
    [Windows.Forms.SendKeys]::SendWait("'$tag-' {+} {(}6*7{)}{ENTER}")
    Wait-Line $one "$tag-42" 'typed keys ran a command'

    $tag = New-Marker
    [Windows.Forms.SendKeys]::SendWait("ping -n 300 127.0.0.1{ENTER}")
    $deadline = (Get-Date).AddSeconds(15)
    do {
        Start-Sleep -Milliseconds 500
        $busy = (@(Get-Panes) | Where-Object { "$($_.id)" -eq $one }).running
    } while (-not $busy -and (Get-Date) -lt $deadline)
    Assert $busy 'Plexi sees that the pane is running something'
    [Windows.Forms.SendKeys]::SendWait('^c')
    Start-Sleep -Seconds 1
    [Windows.Forms.SendKeys]::SendWait("'$tag-' {+} {(}6*7{)}{ENTER}")
    Wait-Line $one "$tag-42" 'Ctrl+C stopped a running command'

    # nano and emacs need Ctrl+X, which Windows apps take as "cut".
    $tag = New-Marker
    [Windows.Forms.SendKeys]::SendWait("'$tag-' {+} [int][Console]::ReadKey{(}1{)}.KeyChar{ENTER}")
    Start-Sleep -Seconds 1
    [Windows.Forms.SendKeys]::SendWait('^x')
    Wait-Line $one "$tag-24" 'Ctrl+X reached the program'

    $tag = New-Marker
    Set-Clipboard "'$tag-' + (6*7)"
    [Windows.Forms.SendKeys]::SendWait('^v{ENTER}')
    Wait-Line $one "$tag-42" 'Ctrl+V pasted'

    $before = @(Get-Panes)
    [Windows.Forms.SendKeys]::SendWait('^+d')
    $deadline = (Get-Date).AddSeconds(15)
    do {
        Start-Sleep -Milliseconds 300
        $new = @(Get-Panes | Where-Object { $_.id -notin $before.id })
    } while (-not $new.Count -and (Get-Date) -lt $deadline)
    Assert ($new.Count -eq 1) 'Ctrl+Shift+D split the pane'
    Wait-Prompt "$($new[0].id)"
    $focused = { (@(Get-Panes) | Where-Object focused).id }
    Assert ((& $focused) -eq $new[0].id) 'the new pane has focus'
    [Windows.Forms.SendKeys]::SendWait('%{LEFT}')
    Start-Sleep -Seconds 1
    Assert ((& $focused) -ne $new[0].id) 'Alt+Left moved focus'
    [Windows.Forms.SendKeys]::SendWait('^+p')
    Start-Sleep -Seconds 1
    Save-Screenshots 'palette'
    [Windows.Forms.SendKeys]::SendWait('{ESC}')
    # Opening Plexi again brings the running one back.
    $null = [Smoke.User32]::ShowWindow($window, 6)
    Start-Sleep -Seconds 1
    Assert ([Smoke.User32]::GetForegroundWindow() -ne $window) 'the window is minimised'
    $again = Start-Process -FilePath $Binary -ArgumentList $profileArgs -PassThru
    $deadline = (Get-Date).AddSeconds(15)
    do { Start-Sleep -Milliseconds 300 } while ([Smoke.User32]::GetForegroundWindow() -ne $window -and (Get-Date) -lt $deadline)
    Assert ([Smoke.User32]::GetForegroundWindow() -eq $window) 'opening Plexi again brings its window to the front'
    Assert ($again.WaitForExit(5000)) 'the second copy handed over and left'
    $null = Invoke-Plexi @('pane', 'close', "$($new[0].id)")
}
# The shells Windows ships with, for people without PowerShell 7.
function Step-Shells {
    $null = Invoke-Plexi @('host', 'stop') -AllowFailure
    $system = [Environment]::SystemDirectory
    $moved = Join-Path $workRoot 'dir-moved'
    try {
        foreach ($shell in @(
            @{ path = "$system\WindowsPowerShell\v1.0\powershell.exe"; prompt = '^PS .*>\s*$'; ask = { param($t) "`"$t`:`" + `$PSVersionTable.PSVersion.Major" }; answer = '5'; cd = "Set-Location '$moved'" },
            @{ path = "$system\cmd.exe"; prompt = '^[A-Z]:\\.*>\s*$'; ask = { param($t) "echo $t`:%OS%" }; answer = 'Windows_NT'; cd = "cd /d $moved" }
        )) {
            $env:SHELL = $shell.path
            Start-PlexiHost
            $pane = New-Pane @('--name', "smoke-$([IO.Path]::GetFileNameWithoutExtension($shell.path))", '--cwd', (Join-Path $workRoot 'dir-one'))
            Wait-Prompt $pane -Prompt $shell.prompt
            $tag = New-Marker
            $null = Ask-Pane $pane (& $shell.ask $tag) "$tag`:$($shell.answer)"
            $null = Invoke-Plexi @('pane', 'send', $pane, "$($shell.cd)`r")
            $deadline = (Get-Date).AddSeconds(10)
            do {
                Start-Sleep -Milliseconds 300
                $cwd = (@(Get-Panes) | Where-Object { "$($_.id)" -eq $pane }).cwd
            } while ($cwd -ne $moved -and (Get-Date) -lt $deadline)
            Assert ($cwd -eq $moved) "$($shell.path) runs, and Plexi follows its folder ($cwd)"
            $null = Invoke-Plexi @('pane', 'close', $pane)
            $null = Invoke-Plexi @('host', 'stop')
        }
    } finally {
        $env:SHELL = $null
        if (-not (Get-HostStatus).ready) { Start-PlexiHost }
    }
}
function Step-Screenshot {
    Save-Screenshots 'window'
}
function Step-Cleanup {
    foreach ($name in 'plexi.log', 'workspace.json') {
        $file = Join-Path $profileDir $name
        if (Test-Path -LiteralPath $file) { Copy-Item -LiteralPath $file -Destination $Evidence }
        else { Log "no $name in the profile" }
    }
    if ((Get-HostStatus).pid) { $null = Invoke-Plexi @('host', 'stop') -AllowFailure }
}

try {
    & "Step-$Step"
    Log "STEP PASSED: $Step"
} catch {
    Log "STEP FAILED: $Step`: $($_.Exception.Message)"
    Log $_.ScriptStackTrace
    $log = Join-Path $profileDir 'plexi.log'
    if ($Step -ne 'cleanup' -and (Test-Path -LiteralPath $log)) {
        Log 'last lines of plexi.log:'
        Get-Content -LiteralPath $log -Tail 60 | ForEach-Object { Write-Host "    $_" }
    }
    exit 1
}
