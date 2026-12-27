# Replace all provider references with in-process test functions before running.
$ErrorActionPreference='Stop'
function Get-StrataTestPool {
    param([bool]$IsPrimordial)
    if($IsPrimordial){throw "Unexpected request for primordial pools"}
    if($script:empty){return}
    [pscustomobject]@{FriendlyName='LabPool';UniqueId='p';Size=240;AllocatedSize=200;Description='test';HealthStatus='Good';IsReadOnly=$true}
}
function Get-StrataTestDisk {
    [CmdletBinding()]
    param($StoragePool,$VirtualDisk)
    if($StoragePool){
        [pscustomobject]@{ObjectId='one';DeviceId=1;FriendlyName='First';Size=120;MediaType='SSD';HealthStatus='OK';SerialNumber='not-for-output'}
        [pscustomobject]@{ObjectId='two';DeviceId=2;FriendlyName='Spare';Size=120;MediaType='SSD';HealthStatus='OK'}
    } elseif($VirtualDisk) {
        if($script:unsupported){throw 'No relationship mapping'}
        [pscustomobject]@{ObjectId='one'}
    } else {throw "Missing scope"}
}
function Get-StrataTestSpace {
    param($StoragePool)
    if(!$StoragePool){throw "Missing pool"}
    [pscustomobject]@{FriendlyName='LabSpace';UniqueId='v';Size=120;HealthStatus='OK';NumberOfColumns=1;NumberOfDataCopies=2;PhysicalDiskRedundancy=1;ResiliencySettingName='Mirror';ProvisioningType='Fixed'}
}
$path=Join-Path $PSScriptRoot '..\src\windows\pool_inventory.ps1'
$code=[IO.File]::ReadAllText($path,[Text.Encoding]::UTF8)
$code=$code.Replace('Get-StoragePool','Get-StrataTestPool').Replace('Get-PhysicalDisk','Get-StrataTestDisk').Replace('Get-VirtualDisk','Get-StrataTestSpace')
$tokens=$null
$errors=$null
$ast=[Management.Automation.Language.Parser]::ParseInput($code,[ref]$tokens,[ref]$errors)
if($errors.Count){throw "Invalid pool test script"}
foreach ($command in $ast.FindAll({param($node) $node -is [Management.Automation.Language.CommandAst]},$true)){
    if($command.GetCommandName() -notmatch '^Get-StrataTest(Pool|Disk|Space)$'){throw "Unexpected command"}
}
$test=[scriptblock]::Create($code)
$script:empty=$false
$script:unsupported=$false
$reply=(& $test) -join "\n"
if($reply -notmatch 'LabSpace' -or $reply -notmatch 'LabPool' -or $reply -notmatch 'Mirror' -or $reply -match 'not-for-output'){throw "Bad fields"}
if(!$reply.Contains(([char]0x25cf).ToString()+' #1') -or !$reply.Contains(([char]0x25cb).ToString()+' #2')){throw "Membership mismatch"}
$script:unsupported=$true
$reply=(& $test) -join "\n"
if(!$reply.Contains('? #1') -or !$reply.Contains('? #2')){throw "Expected unknown membership"}
$script:empty=$true
$reply=(& $test) -join "\n"
if($reply.Contains('LabPool') -or !$reply.Contains('Windows')){throw "Empty list mismatch"}
'PASS: 3 synthetic Windows provider cases. No disk queried.'
