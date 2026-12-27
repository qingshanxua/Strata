$ErrorActionPreference = 'Stop'
$paths=Get-ChildItem -LiteralPath (Join-Path $PSScriptRoot '..\src\windows') -Filter '*.ps1' -File
if ($paths.Count -lt 3) { throw 'Missing embedded adapters' }
foreach($item in $paths){
    $tokens=$null
    $errors=$null
    $code=[IO.File]::ReadAllText($item.FullName,[Text.Encoding]::UTF8)
    $ast=[Management.Automation.Language.Parser]::ParseInput($code,[ref]$tokens,[ref]$errors)
    if ($errors.Count) { throw ($errors | Out-String) }
    $commands=$ast.FindAll({param($node) $node -is [Management.Automation.Language.CommandAst]},$true)
    foreach($command in $commands){
        $name=$command.GetCommandName()
        if (!$name -or $name -match '^(.+\.exe|Get-Strata.+|Assert-Strata.+|Test-Strata.+|Invoke-Strata.+|Add-Strata.+|Remove-Strata.+)$') {continue}
        $meta=Get-Command -Name $name -ErrorAction Stop
        foreach ($part in $command.CommandElements) {
            if ($part -is [Management.Automation.Language.CommandParameterAst] -and !$meta.Parameters.ContainsKey($part.ParameterName)) {throw "$name has no parameter $($part.ParameterName)"}
        }
    }
    Write-Host "PARSED $($item.Name) $($commands.Count) command references. No adapter executed."
}
if ('\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy123' -notmatch '^\\\\\?\\GLOBALROOT\\Device\\HarddiskVolumeShadowCopy([1-9][0-9]*)$') {throw 'Shadow path mismatch'}
if ($Matches[1] -ne '123') {throw 'Shadow number mismatch'}
