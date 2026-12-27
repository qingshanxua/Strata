# PowerShell 7. No real providers, drive letters, external programs or devices.
# Exercise the same decision logic as the embedded adapters with in-memory objects.
# Pin inputs and parse all transformed scripts before running any of the cases.
$ErrorActionPreference='Stop'
$pin=@{
    volume_actions='3091BC8A00A5EC0B3E4FE5455C98E0F87284643CB6B79EF9B9150F11A8F35456'
    shadow_create='4B6D3C437254CBF431BB9A737415FB3EA43850E901F6ACB172893E7AB392DD2C'
    shadow_drop='B4ADFC8FBE8FCD646989E393D6BA3582197BB00452C557A4553A0A688040D516'
    finalize_vhd='F80BB19C3931A7F5421FAB314177D6653B36C00A3D3344B6C7BC7CCD8813E287'
}
$providers=@{
    'Get-Disk'='Read-MockDisk';'Get-Partition'='Read-MockPartition';'Get-Volume'='Read-MockVolume'
    'Get-CimInstance'='Read-MockCim';'Get-PSDrive'='Read-MockLetter';'Set-Disk'='Set-MockDisk'
    'Set-Partition'='Set-MockLetter';'Add-PartitionAccessPath'='Add-MockPath'
    'Remove-PartitionAccessPath'='Remove-MockPath';'Optimize-Volume'='Invoke-MockTrim'
    'Invoke-CimMethod'='New-MockSnapshot';'Remove-CimInstance'='Remove-MockSnapshot'
    'Get-Item'='Read-MockItem';'Mount-DiskImage'='Open-MockVhd';'Dismount-DiskImage'='Close-MockVhd'
    'Get-DiskImage'='Read-MockVhd'
}
function Get-FixtureBlock([string]$Name){
    $file=Join-Path $PSScriptRoot ("../src/windows/"+$Name+".ps1")
    $code=[IO.File]::ReadAllText($file,[Text.Encoding]::UTF8).Replace([string][char]13,'')
    $digest=[Convert]::ToHexString([Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($code)))
    if($pin[$Name] -cne $digest){throw "Adapter changed, first review its simulation substitutions: $Name"}
    if($Name -eq 'finalize_vhd'){
        $code=$code -replace '(?ms)^\$identity=.*?(?=^\$path=)',''
        $code=$code.Replace('& "$env:SystemRoot\System32\dism.exe"','Invoke-MockApply')
        $code=$code.Replace('& "$env:SystemRoot\System32\bcdboot.exe"','Invoke-MockBoot')
        $code=$code.Replace('& "$env:SystemRoot\System32\bcdedit.exe"','Invoke-MockBcd')
        $code=$code.Replace('$LASTEXITCODE','$script:simExit')
        $code=$code.Replace('[IO.Directory]::Exists($p)','$true')
        $code=$code.Replace("[IO.Directory]::Exists("+'$_'+"+':\')",'$false')
        $code=$code.Replace('[IO.File]::Exists([IO.Path]::Combine($windows,''System32\config\SYSTEM''))','$script:sim.systemPresent')
        $code=$code.Replace('[IO.File]::Exists($bcd)','$script:sim.bcdPresent')
    }
    $code=$code.Replace('[IO.Path]::GetPathRoot([Environment]::SystemDirectory)',"'C:\'")
    $code=$code.Replace("[IO.Directory]::Exists("+'$next'+"+':\')",'$script:sim.busy')
    $code=$code.Replace('$env:STRATA_','$script:Mock_')
    foreach($nameKey in $providers.Keys){
        $code=$code -creplace ('(?<![\w-])'+[regex]::Escape($nameKey)+'(?![\w-])'),$providers[$nameKey]
    }
    if($code -match '(?i)\$env:|\.exe\b|IO\.(Directory|File)\]|WindowsIdentity|WindowsPrincipal|\[Environment\]|&\s*["$]'){
        throw "Non-simulated access in $Name"
    }
    $tokens=$null
    $errors=$null
    $ast=[Management.Automation.Language.Parser]::ParseInput($code,[ref]$tokens,[ref]$errors)
    if($errors.Count){throw "Invalid transformed script $Name"}
    $permitted=@('Write-Output','ForEach-Object','Where-Object','ConvertTo-Json','Get-StrataOwnedDisk','Assert-StrataMount','Assert-StrataDirectory','Invoke-MockApply','Invoke-MockBoot','Invoke-MockBcd')+@($providers.Values)
    foreach($c in $ast.FindAll({param($n) $n -is [Management.Automation.Language.CommandAst]},$true)){
        $cmd=$c.GetCommandName()
        if(!$cmd -or $cmd -notin $permitted){throw "Unrecognized command in $Name ($cmd)"}
    }
    if($ast.FindAll({param($n)$n -is [Management.Automation.Language.RedirectionAst]},$true).Count){throw 'No file redirections allowed'}
    [scriptblock]::Create($code)
}
function Test-Invariant([bool]$Value,[string]$Message){if(!$Value){throw $Message}}
function Reset-DiskFixture {
    $script:Mock_DEVICE=8201
    $script:Mock_OFFSET=277MB
    $script:Mock_REGION=1GB
    $script:Mock_BYTES=2GB
    $script:Mock_LSS=512
    $script:Mock_LETTER='V'
    $script:Mock_OWN_SHADOW='56e027ae-97c7-42a7-8282-3264bbd95b12'
    $script:Mock_OWN_NUMBER=4082
    $script:Mock_VHD='X:\simulation\empty.vhdx'
    $script:Mock_DISK_GUID='22dd3daa-84ed-4965-8d22-2573bc98c377'
    $script:Mock_DISK_LEN=2GB
    $script:Mock_ESP=1MB
    $script:Mock_WINDOWS=277MB
    $script:Mock_WIM='X:\simulation\source.wim'
    $script:Mock_INDEX='1'
    $script:simExit=0
    $script:sim=@{
        disk=[pscustomobject]@{Number=8201;UniqueId='lab-id';ObjectId='item-id';Path='test';IsBoot=$false;IsSystem=$false;IsClustered=$false;IsHighlyAvailable=$false;IsOffline=$false;IsReadOnly=$false;Size=2GB;LogicalSectorSize=512;BusType='USB';PartitionStyle='GPT';Guid=$script:Mock_DISK_GUID}
        data=[pscustomobject]@{PartitionNumber=3;UniqueId='data';DiskNumber=8201;Offset=277MB;Size=1GB;DriveLetter='Q';IsReadOnly=$false;IsHidden=$false;IsShadowCopy=$false;IsSystem=$false;IsBoot=$false;IsOffline=$false;GptType='EBD0A0A2-B9E5-4433-87C0-68B6B72699C7';MbrType=7}
        esp=[pscustomobject]@{PartitionNumber=1;DiskNumber=8201;Offset=1MB;Size=260MB;DriveLetter='';IsSystem=$false;IsBoot=$false;GptType='C12A7328-F81F-11D2-BA4B-00A0C93EC93B'}
        systemPresent=$true;bcdPresent=$true;format='NTFS';health='Healthy';paging='C:\pagefile.sys';busy=$false;noop=$false
        status=0;path='\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy4082';snapshot=$false;attached=$false;failOn='';reparse=''
        events=[Collections.Generic.List[string]]::new()
    }
}
function Read-MockDisk {
    [CmdletBinding()]param([Parameter(ValueFromPipeline)]$Record,$Number)
    process { $script:sim.disk }
}
function Read-MockPartition {
    [CmdletBinding()]param([Parameter(ValueFromPipeline)]$Record,$DiskNumber,$DriveLetter,$PartitionNumber)
    process {
        foreach($part in @($script:sim.esp,$script:sim.data)){
            if(($null -eq $DriveLetter -or $DriveLetter -eq $part.DriveLetter) -and
               ($null -eq $PartitionNumber -or $part.PartitionNumber -eq $PartitionNumber)){$part}
        }
    }
}
function Read-MockVolume {
    [CmdletBinding()]param([Parameter(ValueFromPipeline)]$Record,$DriveLetter)
    process {
        $format=if($DriveLetter -and $DriveLetter -eq $script:sim.esp.DriveLetter){'FAT32'}else{$script:sim.format}
        [pscustomobject]@{FileSystem=$format;HealthStatus=$script:sim.health}
    }
}
function Read-MockCim {
    [CmdletBinding()]param($ClassName)
    switch($ClassName){
        Win32_PageFileUsage {[pscustomobject]@{Name=$script:sim.paging}}
        Win32_DiskDrive {[pscustomobject]@{Index=8201;PNPDeviceID='MOCK\EXTERNAL'}}
        Win32_ShadowCopy {
            [pscustomobject]@{ID='599df019-3e4b-4d2b-856b-e59bfe27eb76';DeviceObject='other-test-object'}
            if($script:sim.snapshot){[pscustomobject]@{ID='56e027ae-97c7-42a7-8282-3264bbd95b12';DeviceObject=$script:sim.path}}
        }
        default {throw 'Unknown mock class'}
    }
}
function Read-MockLetter { [CmdletBinding()]param($Name) if($script:sim.busy){'occupied'} }
function Set-MockDisk {
    [CmdletBinding()]param([Parameter(ValueFromPipeline)]$Record,$IsOffline,$IsReadOnly)
    process{
        $script:sim.events.Add('disk')
        if(!$script:sim.noop){
            if($null -ne $IsOffline){$Record.IsOffline=$IsOffline}
            if($null -ne $IsReadOnly){$Record.IsReadOnly=$IsReadOnly}
        }
    }
}
function Set-MockLetter {
    [CmdletBinding()]param([Parameter(ValueFromPipeline)]$Record,$NewDriveLetter)
    process{$script:sim.events.Add('letter');$Record.DriveLetter=$NewDriveLetter}
}
function Add-MockPath {
    [CmdletBinding()]param([Parameter(ValueFromPipeline)]$Record,$AccessPath)
    process{$script:sim.events.Add('path');$Record.DriveLetter=$AccessPath.Substring(0,1)}
}
function Remove-MockPath {
    [CmdletBinding()]param([Parameter(ValueFromPipeline)]$Record,$AccessPath)
    process{ $script:sim.events.Add('remove');if(!$script:sim.noop){$Record.DriveLetter=''} }
}
function Invoke-MockTrim {
    [CmdletBinding()]param([Parameter(ValueFromPipeline)]$Record,[switch]$ReTrim)
    process{if(!$ReTrim){throw 'Wrong mock mode'};$script:sim.events.Add('trim')}
}
function New-MockSnapshot {
    param($ClassName,$MethodName,$Arguments)
    Test-Invariant ($ClassName -eq 'Win32_ShadowCopy' -and $MethodName -eq 'Create' -and $Arguments.Volume -eq 'C:\') 'Unexpected snapshot options'
    $script:sim.events.Add('create')
    $script:sim.snapshot=$script:sim.status -eq 0
    [pscustomobject]@{ReturnValue=$script:sim.status;ShadowID='56e027ae-97c7-42a7-8282-3264bbd95b12'}
}
function Remove-MockSnapshot {
    [CmdletBinding()]param([Parameter(ValueFromPipeline)]$Record)
    process{
        if($Record.ID -ne '56e027ae-97c7-42a7-8282-3264bbd95b12'){throw 'Wrong mock snapshot'}
        $script:sim.events.Add('drop')
        if(!$script:sim.noop){$script:sim.snapshot=$false}
    }
}
function Read-MockItem {
    param($LiteralPath,[switch]$Force)
    [pscustomobject]@{Attributes=if($LiteralPath -eq $script:sim.reparse){1024}else{0}}
}
function Read-MockVhd {
    [CmdletBinding()]param($ImagePath)
    [pscustomobject]@{Attached=$script:sim.attached;ImagePath=$script:Mock_VHD}
}
function Open-MockVhd {
    [CmdletBinding()]param($StorageType,$ImagePath,[switch]$NoDriveLetter,$Access,[switch]$PassThru)
    Test-Invariant ($ImagePath -eq $script:Mock_VHD -and $NoDriveLetter -and $StorageType -eq 'VHDX') 'Unexpected mock attach'
    $script:sim.events.Add('attach')
    $script:sim.attached=$true
}
function Close-MockVhd {
    [CmdletBinding()]param($ImagePath)
    Test-Invariant ($ImagePath -eq $script:Mock_VHD) 'Unexpected detach'
    $script:sim.events.Add('detach')
    $script:sim.attached=$false
}
function Invoke-MockApply {
    Test-Invariant ($args -contains '/Apply-Image' -and $args -contains '/CheckIntegrity' -and $args -contains '/Verify' -and $args -contains '/ApplyDir:Y:\' -and $args -contains '/Index:1') 'Wrong image arguments'
    $script:sim.events.Add('apply')
    $script:simExit=[int]($script:sim.failOn -eq 'apply')
}
function Invoke-MockBoot {
    Test-Invariant ($args -contains '/s' -and $args -contains 'Z:' -and $args -contains 'UEFI' -and $args -contains 'Y:\Windows') 'Wrong boot arguments'
    $script:sim.events.Add('boot')
    $script:simExit=[int]($script:sim.failOn -eq 'boot')
}
function Invoke-MockBcd {
    Test-Invariant ($args -contains '/store' -and $args -contains 'Z:\EFI\Microsoft\Boot\BCD') 'Wrong BCD target'
    $script:sim.events.Add('bcd')
    $script:simExit=[int]($script:sim.failOn -eq 'bcd')
}

$blocks=@{}
foreach($n in $pin.Keys){$blocks[$n]=Get-FixtureBlock $n}
$passed=[Collections.Generic.List[string]]::new()
function Test-MockAction([string]$Label,[string]$Action,[string]$Expected,[scriptblock]$Prepare={},[scriptblock]$Change={},[string]$ErrorText=''){
    Reset-DiskFixture
    $script:Mock_ACTION=$Action
    $script:Mock_PHASE='inspect'
    & $Prepare
    $message=''
    try{
        $plan=(& $blocks.volume_actions) | ConvertFrom-Json
        Test-Invariant ($plan.fingerprint.Length -eq 64 -and $script:sim.events.Count -eq 0) 'Plan produced a side effect'
        $script:Mock_BINDING=$plan.fingerprint
        $script:Mock_PHASE='commit'
        & $Change
        $answer=& $blocks.volume_actions
        $success=switch($Action){'eject'{'MOCK\EXTERNAL'} 'restore'{'STRATA_OFFLINE_CHECKED'} default{'STRATA_ACTION_DONE'}}
        Test-Invariant ($answer -ceq $success) 'Incorrect completion result'
    }catch{$message=$_.Exception.Message}
    $events=$script:sim.events -join ','
    if($events -ne $Expected -or (!$ErrorText -and $message) -or ($ErrorText -and !$message.Contains($ErrorText))){
        throw "Adapter $Label failed. Events [$events]. $message"
    }
    $passed.Add("volume/$Label")
}
Test-MockAction replace-letter add letter
Test-MockAction first-letter add path {$script:sim.data.DriveLetter=''}
Test-MockAction remove-letter remove remove
Test-MockAction optimize trim trim
Test-MockAction mbr trim trim {$script:sim.disk.PartitionStyle='MBR'}
Test-MockAction set-readonly readonly disk
Test-MockAction clear-readonly writable disk {$script:sim.disk.IsReadOnly=$true}
Test-MockAction make-offline offline disk
Test-MockAction make-online online disk {$script:sim.disk.IsOffline=$true}
Test-MockAction external-eject eject ''
Test-MockAction offline-check restore '' {$script:sim.disk.IsOffline=$true}
Test-MockAction in-use restore '' {} {} '已脱机'
Test-MockAction read-only restore '' {$script:sim.disk.IsOffline=$true;$script:sim.disk.IsReadOnly=$true} {} '已脱机'
Test-MockAction changed-identity offline '' {} {$script:sim.disk.UniqueId='another'} '身份已变化'
Test-MockAction changed-letter remove '' {} {$script:sim.data.DriveLetter='L'} '身份已变化'
Test-MockAction changed-boundary trim '' {} {$script:sim.data.Offset++} '分区边界'
Test-MockAction changed-size offline '' {} {$script:sim.disk.Size++} '身份或容量'
Test-MockAction changed-sector offline '' {} {$script:sim.disk.LogicalSectorSize=4096} '身份或容量'
Test-MockAction system-guard readonly '' {$script:sim.disk.IsSystem=$true} {} '系统、引导'
Test-MockAction boot-guard offline '' {$script:sim.data.IsBoot=$true} {} '分页文件'
Test-MockAction cluster-guard readonly '' {$script:sim.disk.IsClustered=$true} {} '群集'
Test-MockAction active-pagefile remove '' {$script:sim.paging='Q:\pagefile.sys'} {} '分页文件'
Test-MockAction hidden trim '' {$script:sim.data.IsHidden=$true} {} '未隐藏'
Test-MockAction unmounted trim '' {$script:sim.data.DriveLetter=''} {} '没有可用'
Test-MockAction esp trim '' {$script:sim.data.GptType=$script:sim.esp.GptType} {} '非基本'
Test-MockAction target-taken add '' {$script:sim.busy=$true} {} '该盘符不可用'
Test-MockAction bad-health trim '' {$script:sim.health='Warning'} {} 'ReTrim'
Test-MockAction unsupported trim '' {$script:sim.format='FAT32'} {} 'ReTrim'
Test-MockAction internal eject '' {$script:sim.disk.BusType='NVMe'} {} '外部 USB'
Test-MockAction verify-online offline disk {$script:sim.noop=$true} {} '未脱机'
Test-MockAction verify-removal remove remove {$script:sim.noop=$true} {} '仍在使用'

function Test-ImageStage([string]$Label,[string]$Module,[string]$Expected,[scriptblock]$Set={},[string]$ErrorText=''){
    Reset-DiskFixture
    if($Module -eq 'shadow_create'){$script:sim.data.DriveLetter='C';$script:sim.data.IsBoot=$true}
    if($Module -eq 'shadow_drop'){$script:sim.snapshot=$true}
    & $Set
    $message=''
    try {
        $output=& $blocks[$Module]
        if($Module -eq 'shadow_create'){
            $status=$output|ConvertFrom-Json
            Test-Invariant ($status.id -eq $script:Mock_OWN_SHADOW -and $status.number -eq 4082 -and $status.length -eq 1GB) 'Unexpected shadow result'
        }elseif($Module -eq 'shadow_drop'){
            Test-Invariant ($output -eq 'STRATA_SNAPSHOT_RELEASED') 'Unexpected cleanup result'
        }else{
            Test-Invariant ($output -eq 'STRATA_UEFI_READY') 'Unexpected deployment result'
        }
    }catch{$message=$_.Exception.Message}
    $events=$script:sim.events -join ','
    if($events -ne $Expected -or (!$ErrorText -and $message) -or ($ErrorText -and !$message.Contains($ErrorText)) -or $script:sim.attached){
        throw "Mock case $Label failed. Events [$events]. $message"
    }
    $passed.Add("$Module/$Label")
}
Test-ImageStage snapshot shadow_create create
Test-ImageStage rejected-4kn shadow_create '' {$script:sim.disk.LogicalSectorSize=4096} '4Kn'
Test-ImageStage failed-provider shadow_create create {$script:sim.status=5} 'VSS'
Test-ImageStage rollback shadow_create 'create,drop' {$script:sim.path='bad'} '新快照路径'
Test-ImageStage release shadow_drop drop
Test-ImageStage already-gone shadow_drop '' {$script:sim.snapshot=$false}
Test-ImageStage changed-path shadow_drop '' {$script:Mock_OWN_NUMBER=999} '快照来源'
Test-ImageStage verify-deletion shadow_drop drop {$script:sim.noop=$true} '仍检测到'
Test-ImageStage apply finalize_vhd 'attach,path,path,apply,boot,bcd,detach'
Test-ImageStage migrate finalize_vhd 'attach,path,path,boot,bcd,detach' {$script:Mock_WIM=''}
Test-ImageStage path-check finalize_vhd '' {$script:sim.reparse=$script:Mock_VHD} '重定向'
Test-ImageStage directory-check finalize_vhd 'attach,path,path,apply,detach' {$script:sim.reparse='Y:\Windows'} '重解析点'
Test-ImageStage disk-id finalize_vhd 'attach,detach' {$script:sim.disk.Guid=[guid]::Empty} '身份或容量'
Test-ImageStage system-disk finalize_vhd 'attach,detach' {$script:sim.disk.IsBoot=$true} '状态不符合'
Test-ImageStage no-letters finalize_vhd 'attach,detach' {$script:sim.busy=$true} '临时盘符'
Test-ImageStage missing-hive finalize_vhd 'attach,path,path,apply,detach' {$script:sim.systemPresent=$false} '缺少 Windows'
Test-ImageStage apply-error finalize_vhd 'attach,path,path,apply,detach' {$script:sim.failOn='apply'} 'DISM'
Test-ImageStage boot-error finalize_vhd 'attach,path,path,apply,boot,detach' {$script:sim.failOn='boot'} 'BCDBoot'
Test-ImageStage bcd-error finalize_vhd 'attach,path,path,apply,boot,bcd,detach' {$script:sim.failOn='bcd'} '离线引导数据库'
Test-ImageStage missing-bcd finalize_vhd 'attach,path,path,apply,boot,detach' {$script:sim.bcdPresent=$false} '未检测到'
[ordered]@{passed=$passed.Count;mode='in-memory provider replacements';cases=$passed;adapter_sha256_lf=$pin}|ConvertTo-Json -Depth 5 -Compress
