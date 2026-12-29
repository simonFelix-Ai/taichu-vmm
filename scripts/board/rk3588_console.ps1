# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
$ErrorActionPreference = 'Stop'
$port = [IO.Ports.SerialPort]::new($PortName, 1500000)
$port.WriteTimeout = 3000
$clock = [Diagnostics.Stopwatch]::StartNew()
$focus = -1
$management = $false
$faultPattern = 'Fatal EL2 trap|Contained fault|Kernel panic|\[ThreadX\] (fault|initialization failed)|\[TAICHU-GUEST\] ERR |\[TXLAT\] (capture running or report pending|no completed capture)'

function Read-Board([string]$Pattern, [double]$Seconds = 8, [switch]$Hide, [switch]$Capture) {
    $until = $clock.Elapsed.TotalSeconds + $Seconds
    $buffer = ''
    while ($clock.Elapsed.TotalSeconds -lt $until) {
        $part = $port.ReadExisting()
        if ($part) {
            if (!$Hide) { [Console]::Write($part) }
            $buffer += $part
            if ($buffer.Length -gt 65536) { $buffer = $buffer.Substring($buffer.Length - 65536) }
            if ($buffer -match $faultPattern) { throw "Board fault: $($Matches[0])" }
            if ($Pattern -and $buffer -match $Pattern) {
                if ($Capture) { return $buffer }
                return
            }
        }
        Start-Sleep -Milliseconds 10
    }
    if ($Pattern) { throw "Timed out waiting for $Pattern (received: $buffer)" }
}

function Send-Line([string]$Line, [string]$Pattern, [double]$Seconds = 8, [switch]$Hide, [switch]$Capture) {
    $port.Write($Line + [char]13)
    Read-Board $Pattern $Seconds -Hide:$Hide -Capture:$Capture
}

function Select-Guest([int]$Slot) {
    for ($attempt = 0; $focus -ne $Slot -and $attempt -lt 3; $attempt++) {
        $port.Write([string][char]29)
        $until = $clock.Elapsed.TotalSeconds + 5
        $buffer = ''
        while ($clock.Elapsed.TotalSeconds -lt $until) {
            $part = $port.ReadExisting()
            if ($part) { [Console]::Write($part); $buffer += $part }
            if ($buffer -match $faultPattern) { throw "Board fault: $($Matches[0])" }
            if ($buffer -match 'Input focus -> (VM0|guest slot ([23])).*switches\)') {
                $script:focus = if ($Matches[1] -eq 'VM0') { 0 } else { [int]$Matches[2] }
                break
            }
            Start-Sleep -Milliseconds 10
        }
    }
    if ($focus -ne $Slot) { throw "Could not select guest slot $Slot" }
}

function Linux-Line([string]$Line, [string]$Marker, [double]$Seconds = 8) {
    Select-Guest 0
    Send-Line (([string][char]27) + '[1;1R' + $Line) "(?m)^$Marker\r?\n" $Seconds
}

function Enter-Management([double]$Seconds = 8) {
    $port.Write([string][char]28)
    Read-Board '\[TAICHU-GUEST\] OK console' $Seconds
    $script:management = $true
}

function Leave-Management {
    Send-Line 'exit' '\[TAICHU-GUEST\] OK exit'
    $script:management = $false
}

function Get-Guests {
    $reply = Send-Line 'list' '\[TAICHU-GUEST\] OK list\r?\n' -Capture
    $slots = @{}
    foreach ($entry in [regex]::Matches($reply, '(?m)\[TAICHU-GUEST\] slot ([23]) (\w+)(?: ([\w-]+))?[^\r\n]*\r?$')) {
        $slots[[int]$entry.Groups[1].Value] = @{
            state = $entry.Groups[2].Value
            name = $entry.Groups[3].Value
        }
    }
    if ($slots.Count -ne 2) { throw 'The VMM did not return both managed slots' }
    return $slots
}

function Remove-Guest([int]$Slot, [string]$State = 'running') {
    if ($State -eq 'empty') { return }
    if ($State -eq 'receiving') {
        Send-Line "unload $Slot" "\[TAICHU-GUEST\] OK unload $Slot\r?\n"
    } else {
        Send-Line "unload $Slot" "(?s)(?=.*\[TAICHU-GUEST\] OK unload $Slot\r?\n)(?=.*\[TAICHU-GUEST\] unloaded slot $Slot\r?\n)"
    }
    $script:focus = -1
    if ((Get-Guests)[$Slot].state -ne 'empty') { throw "Slot $Slot did not stop" }
}

function Install-Rtos([int]$Slot, [byte[]]$Image, [string]$Name, [string]$Label) {
    if ($Image.Length -lt 4 -or $Image.Length -gt 64MB) { throw 'Invalid guest image size' }
    Send-Line "prepare $Slot $Name $($Image.Length)" "\[TAICHU-GUEST\] OK prepare $Slot"
    for ($offset = 0; $offset -lt $Image.Length; $offset += 96) {
        $count = [Math]::Min(96, $Image.Length - $offset)
        $hex = [BitConverter]::ToString($Image, $offset, $count).Replace('-', '')
        Send-Line "data $Slot $hex" ("\[TAICHU-GUEST\] OK data $Slot " + ($offset + $count) + '\r?\n') -Hide
    }
    $started = "\[TAICHU-GUEST\] running slot $Slot $Name\r?\n"
    $heartbeat = "\[$Label\] heartbeat #\d+ tick=\d+ queue_msgs=\d+[^\r\n]*\r?\n"
    Send-Line "start $Slot" "(?s)(?=.*$started)(?=.*$heartbeat)" 15
}

function RT-Line([int]$Slot, [string]$Line, [string]$Pattern) {
    Select-Guest $Slot
    # Let the focus change finish before sending the command through the virtual UART.
    Start-Sleep -Milliseconds 60
    $port.Write($Line)
    Start-Sleep -Milliseconds 40
    $port.Write([string][char]13)
    Read-Board $Pattern
}
