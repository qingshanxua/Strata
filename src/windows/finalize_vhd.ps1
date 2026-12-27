# Runs only after the user requests an offline VHDX deployment. The caller creates
# the disk, table and filesystems in a private directory before this stage.
$identity=[Security.Principal.WindowsIdentity]::GetCurrent()
$principal=[Security.Principal.WindowsPrincipal]::new($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw '需要以管理员身份执行 Windows 映像部署。' }
$path=$env:STRATA_VHD
if (-not $path -or [IO.Path]::GetExtension($path) -ine '.vhdx') { throw '临时 VHDX 路径无效。' }
if ((Get-Item -LiteralPath $path).Attributes -band [IO.FileAttributes]::ReparsePoint) { throw '拒绝重定向的磁盘路径。' }
$mounted=$false
function Get-StrataOwnedDisk {
    $image=Get-DiskImage -ImagePath $path -ErrorAction Stop
    if (-not $image.Attached -or $image.ImagePath -ine $path) { throw '临时虚拟磁盘未就绪。' }
    $disk=@($image | Get-Disk -ErrorAction Stop)
    if ($disk.Count -ne 1 -or $disk[0].IsSystem -or $disk[0].IsBoot -or $disk[0].IsOffline -or $disk[0].IsReadOnly) { throw '虚拟磁盘状态不符合部署要求。' }
    $d=$disk[0]
    if ($d.PartitionStyle -ne 'GPT' -or [guid]$d.Guid -ne [guid]$env:STRATA_DISK_GUID -or [uint64]$d.Size -ne [uint64]$env:STRATA_DISK_LEN) { throw '虚拟磁盘身份或容量不符。' }
    return $d
}
function Assert-StrataMount([string]$letter,[uint64]$offset) {
    $owner=Get-StrataOwnedDisk
    $part=@(Get-Partition -DriveLetter $letter -ErrorAction Stop)
    if ($part.Count -ne 1 -or $part[0].DiskNumber -ne $owner.Number -or $part[0].Offset -ne $offset -or $part[0].IsSystem -or $part[0].IsBoot) { throw '临时盘符已变化。' }
}
function Assert-StrataDirectory([string]$root,[string]$child) {
    $p=$root
    foreach ($item in $child.Split('\')) {
        $p=[IO.Path]::Combine($p,$item)
        if ([IO.Directory]::Exists($p) -and ((Get-Item -LiteralPath $p -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw '目标目录包含重解析点。' }
    }
}
try {
    $null=Mount-DiskImage -StorageType VHDX -ImagePath $path -NoDriveLetter -Access ReadWrite -PassThru -ErrorAction Stop
    $mounted=$true
    $disk=Get-StrataOwnedDisk
    $parts=@($disk | Get-Partition)
    $efi=@($parts | Where-Object { [guid]$_.GptType -eq [guid]'C12A7328-F81F-11D2-BA4B-00A0C93EC93B' -and $_.Offset -eq [uint64]$env:STRATA_ESP })
    $os=@($parts | Where-Object { [guid]$_.GptType -eq [guid]'EBD0A0A2-B9E5-4433-87C0-68B6B72699C7' -and $_.Offset -eq [uint64]$env:STRATA_WINDOWS })
    if ($efi.Count -ne 1 -or $os.Count -ne 1) { throw '找不到预期的 EFI 和 Windows 分区。' }
    $first=$efi[0]
    $second=$os[0]
    $free=@(90..72 | ForEach-Object { [string][char]$_ } | Where-Object { -not (Get-PSDrive -Name $_ -ErrorAction SilentlyContinue) -and -not [IO.Directory]::Exists($_+':\') })
    if ($free.Count -lt 2) { throw '需要两个可用的临时盘符。' }
    $E=$free[0]
    $W=$free[1]
    $esproot=$E+':\'
    $osroot=$W+':\'
    $null=$first | Add-PartitionAccessPath -AccessPath $esproot -ErrorAction Stop
    $null=$second | Add-PartitionAccessPath -AccessPath $osroot -ErrorAction Stop
    Assert-StrataMount $E $first.Offset
    Assert-StrataMount $W $second.Offset
    if ((Get-Volume -DriveLetter $E).FileSystem -ne 'FAT32' -or (Get-Volume -DriveLetter $W).FileSystem -ne 'NTFS') { throw '虚拟盘文件系统核验失败。' }
    if ($env:STRATA_WIM) {
        if ([int]$env:STRATA_INDEX -lt 1) { throw '映像索引无效。' }
        & "$env:SystemRoot\System32\dism.exe" /English /Apply-Image "/ImageFile:$env:STRATA_WIM" "/Index:$env:STRATA_INDEX" "/ApplyDir:$osroot" /CheckIntegrity /Verify
        if ($LASTEXITCODE -ne 0) { throw "DISM 部署未完成，退出码 $LASTEXITCODE。" }
    }
    Assert-StrataMount $E $first.Offset
    Assert-StrataMount $W $second.Offset
    Assert-StrataDirectory $osroot 'Windows\System32\Config'
    Assert-StrataDirectory $osroot 'Windows\Boot\EFI'
    Assert-StrataDirectory $esproot 'EFI\Microsoft\Boot'
    $windows=[IO.Path]::Combine($osroot,'Windows')
    if (-not [IO.File]::Exists([IO.Path]::Combine($windows,'System32\config\SYSTEM'))) { throw '缺少 Windows 系统文件。' }
    # /s selects the VHD's ESP explicitly and suppresses host firmware registration.
    & "$env:SystemRoot\System32\bcdboot.exe" $windows /s ($E+':') /f UEFI /c
    if ($LASTEXITCODE -ne 0) { throw "BCDBoot 未完成，退出码 $LASTEXITCODE。" }
    $bcd=[IO.Path]::Combine($esproot,'EFI\Microsoft\Boot\BCD')
    if (-not [IO.File]::Exists($bcd)) { throw '未检测到引导数据库。' }
    & "$env:SystemRoot\System32\bcdedit.exe" /store $bcd /enum BOOTMGR
    if ($LASTEXITCODE -ne 0) { throw '离线引导数据库验证失败。' }
    Write-Output 'STRATA_UEFI_READY'
} finally {
    if ($mounted) {
        Dismount-DiskImage -ImagePath $path -ErrorAction Stop
        if ((Get-DiskImage -ImagePath $path).Attached) { throw '临时 VHDX 仍被挂载。' }
    }
}
