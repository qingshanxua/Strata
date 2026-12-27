$system=[IO.Path]::GetPathRoot([Environment]::SystemDirectory)
$letter=$system.Substring(0,1)
$part=@(Get-Partition -DriveLetter $letter)
if ($part.Count -ne 1 -or -not $part[0].IsBoot -or $part[0].Size -lt 1GB -or (Get-Volume -DriveLetter $letter).FileSystem -ne 'NTFS') { throw '系统分区不是可支持的 NTFS 启动卷。' }
if (($part[0] | Get-Disk).LogicalSectorSize -ne 512) { throw '暂不支持从 4Kn 运行中系统迁移。' }
$new=Invoke-CimMethod -ClassName Win32_ShadowCopy -MethodName Create -Arguments @{Volume=$system;Context='ClientAccessible'}
if ($new.ReturnValue -ne 0 -or -not $new.ShadowID) { throw "创建系统快照失败，VSS 代码 $($new.ReturnValue)。" }
$id=[guid]$new.ShadowID
try {
    $item=@(Get-CimInstance -ClassName Win32_ShadowCopy | Where-Object { [guid]$_.ID -eq $id })
    if ($item.Count -ne 1 -or $item[0].DeviceObject -notmatch '^\\\\\?\\GLOBALROOT\\Device\\HarddiskVolumeShadowCopy([1-9][0-9]*)$') { throw '未识别新快照路径。' }
    $number=[uint32]$Matches[1]
    [pscustomobject]@{id=$id.ToString();number=$number;length=[uint64]$part[0].Size} | ConvertTo-Json -Compress
} catch {
    Get-CimInstance -ClassName Win32_ShadowCopy | Where-Object { [guid]$_.ID -eq $id } | Remove-CimInstance -ErrorAction Stop
    throw
}
