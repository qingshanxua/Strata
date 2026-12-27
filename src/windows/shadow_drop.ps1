$id=[guid]$env:STRATA_OWN_SHADOW
if ($id -eq [guid]::Empty) { throw '快照 ID 无效。' }
$item=@(Get-CimInstance -ClassName Win32_ShadowCopy | Where-Object { [guid]$_.ID -eq $id })
if ($item.Count -gt 1) { throw '快照 ID 重复。' }
if ($item.Count -eq 1) {
    if ($item[0].DeviceObject -ine ('\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy'+$env:STRATA_OWN_NUMBER)) { throw '快照来源已变化。' }
    $item[0] | Remove-CimInstance -ErrorAction Stop
    if ((Get-CimInstance -ClassName Win32_ShadowCopy | Where-Object { [guid]$_.ID -eq $id })) { throw '仍检测到工作快照。' }
}
Write-Output 'STRATA_SNAPSHOT_RELEASED'
