# Command names are fixed. The caller passes only validated parameters and binds
# the action to the same Windows disk and partition as its prior read-only plan.
$number=[uint32]$env:STRATA_DEVICE
$offset=[uint64]$env:STRATA_OFFSET
$partSize=[uint64]$env:STRATA_REGION
$action=$env:STRATA_ACTION
if ($action -notin 'add','remove','trim','offline','online','readonly','writable','eject','restore') { throw '未识别的设备操作。' }
$candidates=@(Get-Disk -Number $number -ErrorAction Stop)
if ($candidates.Count -ne 1) { throw '磁盘匹配不唯一。' }
$d=$candidates[0]
if ($d.IsBoot -or $d.IsSystem -or $d.IsClustered -or $d.IsHighlyAvailable) { throw '系统、引导、群集和高可用磁盘不支持此操作。' }
if ([uint64]$d.Size -ne [uint64]$env:STRATA_BYTES -or [uint32]$d.LogicalSectorSize -ne [uint32]$env:STRATA_LSS -or -not $d.UniqueId) { throw '磁盘身份或容量已变化。' }
$parts=@()
if (-not $d.IsOffline) { $parts=@(Get-Partition -DiskNumber $number -ErrorAction Stop) }
$used=@(Get-CimInstance -ClassName Win32_PageFileUsage -ErrorAction Stop | ForEach-Object { $_.Name.Substring(0,1) })
foreach ($p in $parts) {
    if ($p.IsBoot -or $p.IsSystem -or ($p.DriveLetter -and [string]$p.DriveLetter -in $used)) { throw '此磁盘含活动系统或分页文件。' }
}
$id=[string]$d.UniqueId+'|'+[string]$d.ObjectId+'|'+[string]$d.Path+'|'+[string]$d.IsOffline
$part=$null
$old=''
$next=$env:STRATA_LETTER
if ($action -in 'add','remove','trim') {
    $found=@($parts | Where-Object { [uint64]$_.Offset -eq $offset -and [uint64]$_.Size -eq $partSize })
    if ($found.Count -ne 1) { throw '分区边界已变化。' }
    $part=$found[0]
    if ($part.IsReadOnly -or $part.IsHidden -or $part.IsShadowCopy -or $part.IsOffline -or $d.IsReadOnly) { throw '请选择联机、可写且未隐藏的普通数据卷。' }
    if ($d.PartitionStyle -eq 'GPT' -and [guid]$part.GptType -ne [guid]'EBD0A0A2-B9E5-4433-87C0-68B6B72699C7') { throw '非基本数据分区。' }
    if ($d.PartitionStyle -eq 'MBR' -and [int]$part.MbrType -notin 1,4,6,7,11,12,14) { throw '非基本 MBR 数据分区。' }
    if ($d.PartitionStyle -notin 'GPT','MBR') { throw '分区表不可用。' }
    $old=([string]$part.DriveLetter).Trim([char]0)
    $id+='|'+[string]$part.UniqueId+'|'+[string]$part.PartitionNumber+'|'+$old
    if ($action -eq 'add') {
        if ($next -notmatch '^[D-Z]$' -or (Get-PSDrive -Name $next -ErrorAction SilentlyContinue) -or [IO.Directory]::Exists($next+':\')) { throw '该盘符不可用。' }
    }
    if ($action -in 'remove','trim' -and $old -notmatch '^[D-Z]$') { throw '当前卷没有可用的数据盘符。' }
    if ($action -eq 'trim') {
        $vol=@($part | Get-Volume -ErrorAction Stop)
        if ($vol.Count -ne 1 -or $vol[0].FileSystem -notin 'NTFS','ReFS' -or $vol[0].HealthStatus -ne 'Healthy') { throw 'ReTrim 要求正常挂载的 NTFS 或 ReFS 卷。' }
    }
}
if ($action -eq 'offline' -and $d.IsOffline) { throw '磁盘已脱机。' }
if ($action -eq 'readonly' -and $d.IsReadOnly) { throw '设备已经只读。' }
if ($action -eq 'writable' -and -not $d.IsReadOnly) { throw '设备当前未设置只读。' }
if ($action -eq 'online' -and -not $d.IsOffline) { throw '磁盘已联机。' }
if ($action -eq 'restore' -and (-not $d.IsOffline -or $d.IsReadOnly)) { throw '整盘写入要求目标磁盘已脱机且未设置只读。' }
if ($action -eq 'eject' -and $d.BusType -notin 'USB','SD','MMC') { throw '仅支持弹出外部 USB 或存储卡设备。' }
$hash=[Security.Cryptography.SHA256]::Create()
try {
    $fingerprint=[BitConverter]::ToString($hash.ComputeHash([Text.Encoding]::UTF8.GetBytes($id))).Replace('-','')
} finally { $hash.Dispose() }
if ($env:STRATA_PHASE -eq 'inspect') {
    [pscustomobject]@{ fingerprint=$fingerprint;old=$old;offline=[bool]$d.IsOffline;readonly=[bool]$d.IsReadOnly } | ConvertTo-Json -Compress
    return
}
if ($env:STRATA_PHASE -ne 'commit' -or $fingerprint -cne $env:STRATA_BINDING) { throw '磁盘或分区身份已变化，请重新检查。' }
switch ($action) {
    'add' {
        if ($old) {
            $part | Set-Partition -NewDriveLetter $next -ErrorAction Stop
        } else {
            $part | Add-PartitionAccessPath -AccessPath ($next+':\') -ErrorAction Stop
        }
        $p=Get-Partition -DriveLetter $next
        if ($p.DiskNumber -ne $number -or $p.Offset -ne $offset) { throw '盘符回读不一致，请刷新。' }
    }
    'remove' {
        $part | Remove-PartitionAccessPath -AccessPath ($old+':\') -ErrorAction Stop
        if ((Get-Partition -DiskNumber $number -PartitionNumber $part.PartitionNumber).DriveLetter -eq $old) { throw '盘符仍在使用。' }
    }
    'trim' {
        $vol[0] | Optimize-Volume -ReTrim -ErrorAction Stop
    }
    'readonly' {
        $d | Set-Disk -IsReadOnly $true -ErrorAction Stop
        if (-not (Get-Disk -Number $number).IsReadOnly) { throw '磁盘只读标记未生效。' }
    }
    'writable' {
        $d | Set-Disk -IsReadOnly $false -ErrorAction Stop
        if ((Get-Disk -Number $number).IsReadOnly) { throw '设备仍受写保护。' }
    }
    'offline' {
        $d | Set-Disk -IsOffline $true -ErrorAction Stop
        if (-not (Get-Disk -Number $number).IsOffline) { throw '磁盘未脱机。' }
    }
    'online' {
        $d | Set-Disk -IsOffline $false -ErrorAction Stop
        if ((Get-Disk -Number $number).IsOffline) { throw '磁盘未联机。' }
    }
    'eject' {
        $pnp=@(Get-CimInstance -ClassName Win32_DiskDrive | Where-Object { $_.Index -eq $number })
        if ($pnp.Count -ne 1 -or -not $pnp[0].PNPDeviceID) { throw '设备实例不唯一。' }
        Write-Output $pnp[0].PNPDeviceID
        return
    }
    'restore' { Write-Output 'STRATA_OFFLINE_CHECKED'; return }
}
Write-Output 'STRATA_ACTION_DONE'
