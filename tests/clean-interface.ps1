# PowerShell 5.1 / 7 on Windows. Render only the bundled practice image in a fresh
# directory. Compare search results with a known no-match and a positive query.
param(
    [Parameter(Mandatory=$true)][string]$Executable,
    [Parameter(Mandatory=$true)][string]$ReportFolder
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$program = Get-Item -LiteralPath $Executable
$practice = Join-Path $program.Directory.FullName 'practice.sdi'
if ($program.Name -ne 'Strata.exe' -or !(Test-Path -LiteralPath $practice -PathType Leaf)) { throw 'Use the extracted Strata package' }
if (Test-Path -LiteralPath $ReportFolder) { throw 'Select a new output directory' }
$root = New-Item -Path $ReportFolder -ItemType Directory
function Read-RegionDigest([Drawing.Bitmap]$Image,[double]$Left,[double]$Top,[double]$Width,[double]$Height) {
    $box = [Drawing.Rectangle]::new([int]($Image.Width*$Left),[int]($Image.Height*$Top),[int]($Image.Width*$Width),[int]($Image.Height*$Height))
    $bits = $Image.LockBits($box,[Drawing.Imaging.ImageLockMode]::ReadOnly,[Drawing.Imaging.PixelFormat]::Format32bppArgb)
    try {
        $row = $box.Width * 4
        $bytes = [byte[]]::new($row * $box.Height)
        for ($i=0; $i -lt $box.Height; $i++) {
            $ptr = [IntPtr]::Add($bits.Scan0,$i*$bits.Stride)
            [Runtime.InteropServices.Marshal]::Copy($ptr,$bytes,$i*$row,$row)
        }
        $sha = [Security.Cryptography.SHA256]::Create()
        try {
            ([BitConverter]::ToString($sha.ComputeHash($bytes))).Replace('-', '')
        } finally { $sha.Dispose() }
    } finally { $Image.UnlockBits($bits) }
}
function Invoke-SearchPreview([string]$Term,[int]$Index) {
    $dest = Join-Path $root.FullName ("term-{0}.png" -f $Index)
    $cfg = [Diagnostics.ProcessStartInfo]::new()
    $cfg.UseShellExecute = $false
    $cfg.CreateNoWindow = $true
    $cfg.FileName = $program.FullName
    $cfg.WorkingDirectory = $program.Directory.FullName
    $cfg.Arguments = "--practice --snapshot `"$dest`" --page 0 --search `"$Term`""
    $task = [Diagnostics.Process]::Start($cfg)
    try {
        if (!$task.WaitForExit(90000)) { $task.Kill(); throw 'Practice view timed out' }
        if ($task.ExitCode -ne 0) { throw 'Practice view failed' }
    } finally { $task.Dispose() }
    $frame = [Drawing.Bitmap]::new($dest)
    try {
        if ($frame.Width -lt 760 -or $frame.Height -lt 500) { throw 'Frame too small' }
        [ordered]@{
            index = $Index
            width = $frame.Width
            height = $frame.Height
            frame = (Get-FileHash -LiteralPath $dest -Algorithm SHA256).Hash
            results = Read-RegionDigest $frame 0.28 0.51 0.44 0.18
        }
    } finally { $frame.Dispose() }
}
$terms = @('ZZZ-no-such-entry-85uv','分区','二维码图片','显示高级版本升级提示','用户中心','访问软件网站','访问软件论坛','检查新版本','购买本软件','输入注册码')
$data = @(for ($i=0; $i -lt $terms.Count; $i++) { Invoke-SearchPreview $terms[$i] $i })
if (($data.frame | Sort-Object -Unique).Count -ne $data.Count) { throw 'Search terms were not reflected independently' }
if ($data[0].results -eq $data[1].results) { throw 'Control query did not produce results' }
for ($i=2; $i -lt $terms.Count; $i++) {
    if ($data[$i].results -ne $data[0].results) { throw "Result differs from reference at query $i" }
}
[ordered]@{
    sha256=(Get-FileHash -LiteralPath $program.FullName -Algorithm SHA256).Hash
    controls=2
    omitted=$terms.Count-2
    matched_empty=8
    evidence=$data
} | ConvertTo-Json -Compress -Depth 4
