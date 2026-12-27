# Inspect only storage pools recognized by the Windows Storage provider.
# Do not print serial numbers, volume access paths or node credentials.
$registered = @(Get-StoragePool -IsPrimordial $false)
if ($registered.Count -eq 0) {
    'Windows 暂未加载用户存储池。若有成员镜像，请在「虚拟磁盘 › 存储池」读取。'
}
foreach ($pool in $registered) {
    $members = @(Get-PhysicalDisk -StoragePool $pool)
    $spaces = @(Get-VirtualDisk -StoragePool $pool)
    "存储池　$($pool.FriendlyName)　　$($pool.HealthStatus)"
    "标识　$($pool.UniqueId)　　只读　$($pool.IsReadOnly)"
    if ($pool.Description) { "说明　$($pool.Description)" }
    "容量　$($pool.Size) B　　已分配　$($pool.AllocatedSize) B　　成员　$($members.Count)　　存储空间　$($spaces.Count)"
    "状态　$(@($pool.OperationalStatus) -join ' / ')"
    foreach ($space in $spaces) {
        "  ───　$($space.FriendlyName)　　$($space.HealthStatus)"
        "  标识　$($space.UniqueId)"
        if ($space.Description) { "  说明　$($space.Description)" }
        "  逻辑容量　$($space.Size) B　　占用　$($space.FootprintOnPool) B　　置备　$($space.ProvisioningType)"
        "  布局　$($space.ResiliencySettingName)　　列数　$($space.NumberOfColumns)　　副本　$($space.NumberOfDataCopies)　　容错盘数　$($space.PhysicalDiskRedundancy)"
        $usage = @{}
        $known = $true
        try {
            foreach ($device in @(Get-PhysicalDisk -VirtualDisk $space -ErrorAction Stop)) {
                if ($device.ObjectId) { $usage[[string]$device.ObjectId] = $true }
            }
        } catch { $known = $false }
        if ($known) { '  ● 当前空间关联　 ○ 池中其他成员' }
        else { '  ? 当前提供程序没有返回成员关系' }
        foreach ($device in $members) {
            $symbol = '?'
            if ($known -and $device.ObjectId) {
                if ($usage.ContainsKey([string]$device.ObjectId)) { $symbol = '●' } else { $symbol = '○' }
            }
            "  $symbol #$($device.DeviceId)  $($device.FriendlyName)  $($device.MediaType)  $($device.Size) B  $($device.HealthStatus)  $(@($device.OperationalStatus) -join '/')"
        }
    }
    if ($spaces.Count -eq 0) {
        foreach ($device in $members) {
            "  #$($device.DeviceId)  $($device.FriendlyName)  $($device.Size) B  $($device.HealthStatus)"
        }
    }
    ''
}
