# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
param(
    [Parameter(Mandatory=$true)]
    [ValidateSet('Inspect', 'Boot', 'Load', 'Unload', 'Replace', 'PrepareCompare')]
    [string]$Action,
    [ValidatePattern('^COM[1-9][0-9]{0,2}$')][string]$PortName = 'COM3',
    [ValidateSet(2, 3)][int]$Slot = 3,
    [ValidateSet('ThreadX', 'FreeRTOS')][string]$Guest = 'ThreadX',
    [string]$GuestImage,
    [string]$ImageDirectory,
    [string]$VmmImage,
    [string]$RamLoader
)

. (Join-Path $PSScriptRoot 'rk3588_console.ps1')
$prompt = '(?m)^=> *(?:\r?$)'
$guestConsole = $false

function Open-Board {
    $port.Open()
    try {
        Enter-Management 2
        $script:guestConsole = $true
        return 'running'
    } catch {
        if ($_.Exception.Message -notlike 'Timed out waiting*') { throw }
    }
    Send-Line '' $prompt 4
    return 'uboot'
}

function Print-Slots {
    $slots = Get-Guests
    foreach ($id in 2, 3) {
        [Console]::WriteLine("STUDIO_SLOT $id $($slots[$id].state) $($slots[$id].name)")
    }
}

function Enter-UBoot {
    Leave-Management
    Select-Guest 0
    $port.Write(([string][char]27) + '[1;1Rreboot -f' + [char]13)
    $script:guestConsole = $false
    $until = $clock.Elapsed.TotalSeconds + 50
    $interruptAfter = $clock.Elapsed.TotalSeconds + 25
    $text = ''
    while ($clock.Elapsed.TotalSeconds -lt $until) {
        $chunk = $port.ReadExisting()
        if ($chunk) {
            [Console]::Write($chunk)
            $text += $chunk
            if ($text -match $prompt) { return }
            if ($text -match 'U-Boot SPL board init') { $interruptAfter = 0 }
            if ($text.Length -gt 65536) { $text = $text.Substring($text.Length - 65536) }
        }
        if ($clock.Elapsed.TotalSeconds -ge $interruptAfter) { $port.Write([string][char]3) }
        Start-Sleep -Milliseconds 40
    }
    throw 'The board did not stop at the U-Boot prompt after reboot'
}

function Read-RamAck([int]$Wanted) {
    $until = $clock.Elapsed.TotalSeconds + 4
    while ($clock.Elapsed.TotalSeconds -lt $until) {
        try { $byte = $port.ReadByte() } catch [TimeoutException] { continue }
        if ($byte -eq $Wanted) { return }
        if ($byte -eq 21) { throw 'The U-Boot RAM loader rejected the transfer' }
    }
    throw 'No acknowledgement from the U-Boot RAM loader'
}

function Test-RamCrc([uint32]$Address, [int]$Size, [uint32]$Expected) {
    $reply = Send-Line ('crc32 {0:x} {1:x}' -f $Address, $Size) $prompt 8 -Capture
    if ($reply -notmatch '==>\s+([0-9a-f]{8})') { throw 'U-Boot did not report a RAM CRC32' }
    return [Convert]::ToUInt32($Matches[1], 16) -eq $Expected
}

function Write-Ram([uint32]$Address, [byte[]]$Bytes, [int]$Offset, [int]$Count) {
    $header = [byte[]]::new(8)
    [BitConverter]::GetBytes($Address).CopyTo($header, 0)
    [BitConverter]::GetBytes($Count).CopyTo($header, 4)
    $port.Write("go 0x40000000" + [char]13)
    Read-RamAck 5
    $port.Write($header, 0, $header.Length)
    Read-RamAck 6
    for ($sent = 0; $sent -lt $Count; $sent += 4096) {
        $block = [Math]::Min(4096, $Count - $sent)
        $port.Write($Bytes, $Offset + $sent, $block)
        Read-RamAck 6
    }
    Read-Board "(?s)rc = 0x0.*$prompt" 5
}

function Transfer-Ram([string]$Name, [byte[]]$Bytes, [uint32]$Address, [int]$ChunkSize) {
    for ($offset = 0; $offset -lt $Bytes.Length; $offset += $ChunkSize) {
        $count = [Math]::Min($ChunkSize, $Bytes.Length - $offset)
        $expected = [Rk3588Crc]::Check($Bytes, $offset, $count)
        $begin = [uint32]($Address + $offset)
        if (!(Test-RamCrc $begin $count $expected)) {
            [Console]::WriteLine("RAM $Name $offset/$($Bytes.Length) bytes")
            Write-Ram $begin $Bytes $offset $count
            if (!(Test-RamCrc $begin $count $expected)) {
                throw "RAM CRC32 mismatch for $Name at offset $offset"
            }
        }
    }
    [Console]::WriteLine("RAM $Name $($Bytes.Length) bytes verified")
}

function Read-Image([string]$Path, [int]$Limit) {
    $file = Get-Item -LiteralPath $Path
    if ($file.Length -lt 4 -or $file.Length -gt $Limit) {
        throw "Invalid image size: $Path"
    }
    return ,([IO.File]::ReadAllBytes($Path))
}

if ($Action -eq 'Boot') {
    $loader = Read-Image $RamLoader 4096
    if ($loader.Length % 4 -ne 0) { throw 'The RAM loader is not word-aligned' }
    $vmm = Read-Image $VmmImage 16MB
    $linux = Read-Image (Join-Path $ImageDirectory 'Image') 62MB
    $dtb = Read-Image (Join-Path $ImageDirectory 'linux-guest-interactive.dtb') 1MB
    $rootfs = Read-Image (Join-Path $ImageDirectory 'initramfs.cpio.gz') 16MB
    $free = Read-Image (Join-Path $ImageDirectory 'freertos.bin') 64MB
    Add-Type -TypeDefinition @'
using System;
public static class Rk3588Crc {
    static readonly uint[] Table = BuildTable();
    static uint[] BuildTable() {
        var table = new uint[256];
        for (uint i = 0; i < 256; i++) {
            uint value = i;
            for (int bit = 0; bit < 8; bit++)
                value = (value >> 1) ^ ((value & 1) != 0 ? 0xedb88320u : 0);
            table[i] = value;
        }
        return table;
    }
    public static uint Check(byte[] data, int offset, int count) {
        uint crc = 0xffffffffu;
        for (int i = offset; i < offset + count; i++)
            crc = Table[(crc ^ data[i]) & 255] ^ (crc >> 8);
        return ~crc;
    }
}
'@
} elseif ($Action -in @('Load', 'Replace')) {
    $image = Read-Image $GuestImage 64MB
}

try {
    $mode = Open-Board
    if ($Action -eq 'Boot') {
        if ($mode -eq 'running') { Enter-UBoot }
        # Drain the final autoboot interrupt and obtain a fresh command prompt.
        Start-Sleep -Milliseconds 150
        $port.DiscardInBuffer()
        Send-Line '' $prompt
        Send-Line 'version' "(?s)U-Boot [0-9].*$prompt"
        # The board firmware preloads its DTB here. Check it even on U-Boot builds without the fdt command.
        Send-Line 'md.l 0x08300000 1' "(?sm)^0?8300000:\s+edfe0dd0.*$prompt"
        $fdt = Send-Line 'help fdt' $prompt -Capture
        if ($fdt -notmatch 'Unknown command') {
            Send-Line 'fdt addr 0x08300000' $prompt
            Send-Line 'fdt print / compatible' "(?s)rockchip,rk3588.*$prompt"
        }
        for ($i = 0; $i -lt $loader.Length; $i += 4) {
            Send-Line ('mw.l {0:x} {1:x8}' -f (0x40000000 + $i), [BitConverter]::ToUInt32($loader, $i)) $prompt -Hide
        }
        $port.ReadTimeout = 250
        Transfer-Ram 'VMM' $vmm 0x40200000 16MB
        Transfer-Ram 'Linux DTB' $dtb 0x54000000 1MB
        Transfer-Ram 'initramfs' $rootfs 0x55000000 16MB
        Transfer-Ram 'FreeRTOS' $free 0x72000000 64MB
        Transfer-Ram 'Linux' $linux 0x50200000 2MB

        Send-Line 'booti 0x40200000 - 0x08300000' '(?sm)Linux[^\r\n]*BusyBox ready on Taichu.*^[~/]\s+#\s*' 75
        $script:guestConsole = $true
        $script:focus = 0
        Linux-Line 'printf "STUDIO_LINUX_%s=" ONLINE; cat /sys/devices/system/cpu/online' 'STUDIO_LINUX_ONLINE=0-1'
        RT-Line 2 'status' '\[FreeRTOS\] status: tick=\d+ queue_msgs=\d+[^\r\n]*\r?\n'
        Enter-Management
        $mode = 'running'
    }

    if ($mode -eq 'running') {
        if ($Action -in @('Load', 'Unload', 'Replace', 'PrepareCompare')) {
            $slots = Get-Guests
            if ($Action -eq 'PrepareCompare') {
                if ($slots[2].state -ne 'running' -or $slots[2].name -ne 'freertos-vm1') {
                    throw 'The comparison needs the RAM-booted FreeRTOS in slot 2'
                }
                if ($slots[3].state -ne 'empty') {
                    if ($slots[3].state -ne 'running' -or $slots[3].name -notin @('threadx', 'threadx-slot3')) {
                        throw 'The comparison expects an empty slot 3 or a running ThreadX in slot 3'
                    }
                    [Console]::WriteLine('STUDIO_RESTORE_THREADX')
                    Remove-Guest 3 $slots[3].state
                }
            } else {
                if ($Action -eq 'Load' -and $slots[$Slot].state -ne 'empty') {
                    throw "Slot $Slot is occupied. Choose replace or unload first."
                }
                if ($Action -in @('Unload', 'Replace')) {
                    Remove-Guest $Slot $slots[$Slot].state
                }
                if ($Action -in @('Load', 'Replace')) {
                    $name = if ($Guest -eq 'ThreadX') {
                        if ($Slot -eq 3) { 'threadx-slot3' } else { 'threadx' }
                    } else {
                        if ($Slot -eq 3) { 'freertos-slot3' } else { 'freertos-vm1' }
                    }
                    Install-Rtos $Slot $image $name $Guest
                }
            }
        }
        Print-Slots
        Leave-Management
    } elseif ($Action -ne 'Inspect') {
        throw 'First boot Taichu from the RAM boot controls'
    }
    [Console]::WriteLine("STUDIO_BOARD $mode")
} finally {
    if ($port.IsOpen) {
        try {
            if ($management) { Leave-Management }
            if ($guestConsole) { Select-Guest 0 }
        } finally { $port.Dispose() }
    }
}
