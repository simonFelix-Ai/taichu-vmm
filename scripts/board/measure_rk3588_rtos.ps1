# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
param(
    [Parameter(Mandatory=$true)]
    [ValidateSet('FreeRTOS', 'ThreadX', 'Triple')]
    [string]$Mode,
    [string]$ThreadXImage,
    [string]$PortName = 'COM3',
    [ValidateRange(1, 100)]
    [int]$Trials = 2,
    [ValidateRange(0, 86400)]
    [int]$StressSeconds = 150,
    [ValidateRange(0, 30)]
    [int]$ThroughputTrials = 3,
    [switch]$UseRunningGuests
)

. (Join-Path $PSScriptRoot 'rk3588_console.ps1')
$load = $false

function Write-LinuxStat([string]$Name) {
    Linux-Line ('printf "RTSTAT_%s_BEGIN\n" '+$Name+'; cat /proc/uptime; grep "^cpu[01] " /proc/stat; cat /sys/devices/system/cpu/online; printf "RTSTAT_%s_END\n" '+$Name) "RTSTAT_${Name}_END"
}

function Stop-LinuxLoad {
    Linux-Line 'kill "$RTA" "$RTB"; wait "$RTA" "$RTB" 2>/dev/null; printf "RTLOAD_%s\n" STOPPED' 'RTLOAD_STOPPED'
    $script:load = $false
}

function Measure-LinuxThroughput {
    Linux-Line 'RTSha() { busybox dd if=/dev/zero bs=1M count=256 2>/dev/null | busybox sha256sum; }; printf "RTSHA_%s\n" READY' 'RTSHA_READY'
    for ($i = 1; $i -le $ThroughputTrials; $i++) {
        $line = 'read TA _ </proc/uptime; RTSha & PA=$!; RTSha & PB=$!; wait "$PA"; wait "$PB"; read TB _ </proc/uptime; printf "RTSHA_%s %s %s\n" '+$i+' "$TA" "$TB"'
        Linux-Line $line "RTSHA_$i \d+\.\d+ \d+\.\d+" 30
    }
}

function Write-RTStatus([string]$Label) {
    [Console]::WriteLine("RTSTATUS $Label")
    if ($Mode -ne 'ThreadX') {
        RT-Line 2 'status' '\[FreeRTOS\] status: tick=\d+ queue_msgs=\d+.*tasks=\d+\r?\n'
    }
    if ($Mode -ne 'FreeRTOS') {
        RT-Line $threadxSlot 'status' '\[ThreadX\] status: tick=\d+ queue_msgs=\d+\r?\n'
    }
}

function Invoke-Capture([string]$Label) {
    [Console]::WriteLine("RTCASE $Label")
    $fields = ' samples=2048 freq=\d+ overruns=\d+ early=\d+ rebases=\d+ irq_p99=\d+ irq_max=\d+ dispatch_p99=\d+ dispatch_max=\d+ jitter_p99=\d+ jitter_max=\d+\r?\n'
    $free = '\[RTLAT\]' + $fields
    $threadx = '\[TXLAT\]' + $fields
    if ($Mode -eq 'Triple') {
        # Keep the windows overlapping and collect the reports one at a time.
        RT-Line 3 'latency hold' '\[TXLAT\] capture started'
        Start-Sleep -Milliseconds 600
        RT-Line 2 'latency' '\[RTLAT\] capture started'
        Read-Board $free 32
        RT-Line 3 'report' $threadx
    } elseif ($Mode -eq 'ThreadX') {
        RT-Line $threadxSlot 'latency' '\[TXLAT\] capture started'
        Read-Board $threadx 32
    } else {
        RT-Line 2 'latency' '\[RTLAT\] capture started'
        Read-Board $free 32
    }
}

$threadxSlot = if ($Mode -eq 'Triple') { 3 } else { 2 }
if ($Mode -ne 'FreeRTOS' -and !$UseRunningGuests) {
    if (!$ThreadXImage) { throw '-ThreadXImage is required for this mode' }
    $image = [IO.File]::ReadAllBytes($ThreadXImage)
    if ($image.Length -lt 4 -or $image.Length -gt 64MB) { throw 'Invalid guest image size' }
}

try {
    $port.Open()
    Write-LinuxStat 'before'
    Enter-Management
    $slots = Get-Guests
    $freeReady = $slots[2].state -eq 'running' -and $slots[2].name -eq 'freertos-vm1'
    $threadxReady = $slots[$threadxSlot].state -eq 'running' -and $slots[$threadxSlot].name -in @('threadx', 'threadx-slot3')
    if ($Mode -eq 'ThreadX') {
        if ($slots[3].state -ne 'empty' -or !($freeReady -or $threadxReady)) {
            throw 'The same-core ThreadX test requires FreeRTOS or ThreadX in slot 2 and slot 3 empty'
        }
        if (!$UseRunningGuests) {
            Remove-Guest 2 $slots[2].state
            Install-Rtos 2 $image 'threadx' 'ThreadX'
        } elseif (!$threadxReady) {
            throw 'ThreadX is not running in slot 2'
        }
    } elseif ($Mode -eq 'Triple') {
        if (!$freeReady -or (!$threadxReady -and $slots[3].state -ne 'empty')) {
            throw 'The triple test requires FreeRTOS in slot 2 and ThreadX or an empty slot 3'
        }
        if (!$threadxReady) {
            if ($UseRunningGuests) { throw 'ThreadX is not running in slot 3' }
            Install-Rtos 3 $image 'threadx' 'ThreadX'
        }
    } elseif (!$freeReady -or $slots[3].state -ne 'empty') {
        throw 'The FreeRTOS baseline requires FreeRTOS in slot 2 and slot 3 empty'
    }
    Leave-Management

    if ($Mode -ne 'ThreadX') {
        RT-Line 2 'quiet' '\[FreeRTOS\] periodic heartbeat output muted'
    }
    if ($Mode -ne 'FreeRTOS') {
        RT-Line $threadxSlot 'quiet' '\[ThreadX\] periodic heartbeat output muted'
    }
    # The guest prints its first three heartbeats even in quiet mode.
    Read-Board '' 3
    Write-RTStatus 'before'
    Write-LinuxStat 'idle_begin'
    for ($i = 1; $i -le $Trials; $i++) { Invoke-Capture "idle_$i" }
    Write-LinuxStat 'idle_end'

    $loadLimit = [Math]::Max($StressSeconds, $Trials * 34) + 60
    Linux-Line ('busybox timeout {0} busybox yes >/dev/null & RTA=$!; busybox timeout {0} busybox yes >/dev/null & RTB=$!; kill -0 "$RTA" "$RTB" && printf "RTLOAD_%s\n" READY' -f $loadLimit) 'RTLOAD_READY'
    $load = $true
    $started = $clock.Elapsed.TotalSeconds
    Write-LinuxStat 'load_begin'
    for ($i = 1; $i -le $Trials; $i++) { Invoke-Capture "load_$i" }
    while (($left = $StressSeconds - ($clock.Elapsed.TotalSeconds - $started)) -gt 0) {
        Read-Board '' ([Math]::Min(10, $left))
    }
    Write-LinuxStat 'load_end'
    Linux-Line 'kill -0 "$RTA" "$RTB" && printf "RTLOAD_%s\n" ALIVE' 'RTLOAD_ALIVE'
    Stop-LinuxLoad
    if ($ThroughputTrials -gt 0) { Measure-LinuxThroughput }
    Write-RTStatus 'after'
    Enter-Management
    Send-Line 'list' '\[TAICHU-GUEST\] OK list'
    Leave-Management
    [Console]::WriteLine("RTVERIFIED $Mode")
} finally {
    if ($port.IsOpen) {
        try {
            if ($management) { Leave-Management }
            Select-Guest 0
            if ($load) { Stop-LinuxLoad }
        } finally { $port.Dispose() }
    }
}
