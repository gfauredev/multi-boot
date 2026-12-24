# End-to-end tests of the multiboot command line on Windows (the Linux and
# macOS twin is cli.sh): every command, on image files and on a VHD
# attached as a physical drive, as a user runs them.
#
#   pwsh ci/e2e/cli.ps1 -Mb multiboot.exe -TestData DIR -Mode file
#   pwsh ci/e2e/cli.ps1 -Mb multiboot.exe -TestData DIR -Mode device
#
# DIR holds test.iso, test.img and tool.efi (nix/test-isos.nix) and,
# optionally, secure-boot\ (a signed bundle). $env:MB_VERSION, if set, is
# the version multiboot must report. Device mode needs an administrator.
param(
    [Parameter(Mandatory)] [string] $Mb,
    [Parameter(Mandatory)] [string] $TestData,
    [Parameter(Mandatory)] [ValidateSet('file', 'device')] [string] $Mode
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$Mb = (Resolve-Path $Mb).Path
$TD = (Resolve-Path $TestData).Path
$base = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { [IO.Path]::GetTempPath() }
$Work = Join-Path $base ("mb-e2e-" + [Guid]::NewGuid().ToString('N').Substring(0, 8))
New-Item -ItemType Directory $Work | Out-Null
Push-Location $Work
$script:n = 0

function Step([string] $what) {
    $script:n++
    Write-Output "`n=== $script:n. $what"
}
function Fail([string] $why) {
    if ($env:GITHUB_ACTIONS) { Write-Output "::error title=CLI e2e ($Mode, step $script:n)::$why" }
    throw "FAIL: $why"
}
# Runs multiboot; its output as one string (also shown).
function Mb {
    $out = & $Mb @args 2>&1 | Out-String
    $out | Out-Host
    return $out
}
# multiboot fails, its output matching $pattern.
function ExpectFail([string] $pattern) {
    $PSNativeCommandUseErrorActionPreference = $false
    $out = & $Mb @args 2>&1 | Out-String
    $code = $LASTEXITCODE
    $global:LASTEXITCODE = 0
    if ($code -eq 0) { Fail "succeeded, expected an error: $args" }
    if ($out -notmatch $pattern) { Fail "error of '$args' lacks /$pattern/: $out" }
}
function Has([string] $text, [string[]] $patterns) {
    foreach ($p in $patterns) {
        if ($text -notmatch "(?m)$p") { Fail "output lacks /$p/" }
    }
}
# The architecture an .exe is built for (its PE header), as multiboot names it.
function Arch([string] $exe) {
    $b = [IO.File]::ReadAllBytes($exe)
    $machine = [BitConverter]::ToUInt16($b, [BitConverter]::ToInt32($b, 0x3c) + 4)
    switch ($machine) {
        0x014c { return 'x86' }
        0x8664 { return 'x86_64' }
        0xaa64 { return 'aarch64' }
        default { Fail ('{0}: unknown PE machine {1:x4}' -f $exe, $machine) }
    }
}
function Blank([string] $name, [int] $mib) {
    $p = Join-Path $Work $name
    $f = [IO.File]::Create($p)
    $f.SetLength([int64]$mib * 1MB)
    $f.Close()
    return $p
}
# The data partition's file PATH, saved as LOCAL, byte for byte (the
# PowerShell pipeline and Start-Process both re-encode output as text).
function CatTo([string] $target, [string] $path, [string] $local) {
    $psi = [Diagnostics.ProcessStartInfo]::new($Mb)
    foreach ($a in 'cat', $target, $path) { $psi.ArgumentList.Add($a) }
    $psi.RedirectStandardOutput = $true
    $psi.UseShellExecute = $false
    $p = [Diagnostics.Process]::Start($psi)
    $f = [IO.File]::Create((Join-Path $Work $local))
    $p.StandardOutput.BaseStream.CopyTo($f)
    $f.Close()
    $p.WaitForExit()
    if ($p.ExitCode -ne 0) { Fail "cat $path failed" }
}
function SameFile([string] $a, [string] $b) {
    $a = Join-Path $Work $a
    $b = Join-Path $Work $b
    if ((Get-FileHash $a).Hash -ne (Get-FileHash $b).Hash) { Fail "$a and $b differ" }
}
function Populate([string] $t, [string[]] $extra = @()) {
    Mb add $t (Join-Path $TD test.iso) (Join-Path $TD test.img) (Join-Path $TD tool.efi) --dest /isos @extra | Out-Null
    $list = Mb list $t @extra
    Has $list @('^/isos/test\.iso .*MB_PAYLOAD', '^/isos/test\.img .*disk image \(GPT', '^/isos/tool\.efi .*EFI application \(x64\)')
    $plan = Mb explain $t @extra
    Has $plan @('medium: +Cd \(2048-byte blocks\)', 'medium: +Disk \(512-byte blocks\)', 'handoff: firmware-only')
}

function FileMode {
    Step 'version'
    $v = (& $Mb --version | Out-String).Trim()
    Write-Output $v
    if ($env:MB_VERSION -and $v -ne "multiboot $env:MB_VERSION") { Fail "version $v, expected $env:MB_VERSION" }

    Step 'install (GPT, exFAT): dry run writes nothing'
    $img = Blank stick.img 1024
    $before = (Get-FileHash $img).Hash
    $plan = Mb install $img --yes --dry-run
    Has $plan @('GPT', 'MBDATA +exFAT', 'MBEFI +ESP')
    if ((Get-FileHash $img).Hash -ne $before) { Fail '--dry-run changed the image' }
    Mb install $img --yes --seed 1 | Out-Null
    $check = Mb check $img
    Has $check @('^GPT: primary ok backup ok', 'BOOTX64\.EFI', 'BIOS boot: installed', 'data: exFAT label "MULTIBOOT"', '^ok')

    Step 'add, list, explain'
    Populate $img
    ExpectFail 'exists|--force' add $img (Join-Path $TD tool.efi) --dest /isos
    Mb add $img (Join-Path $TD tool.efi) --dest /isos --force | Out-Null
    Mb check $img | Out-Null

    Step 'put, cat, rm'
    $cfg = Join-Path $Work config.json
    [IO.File]::WriteAllText($cfg, "{ `"timeout`": 3 }`n")
    Mb put $img $cfg /multiboot/config.json | Out-Null
    CatTo $img /multiboot/config.json back.json
    SameFile config.json back.json
    $blob = Join-Path $Work blob.bin
    $bytes = New-Object byte[] 3000000
    [Array]::Copy([IO.File]::ReadAllBytes((Join-Path $TD test.img)), $bytes, $bytes.Length)
    [IO.File]::WriteAllBytes($blob, $bytes)
    Mb put $img $blob /data/deep/blob.bin | Out-Null
    CatTo $img /data/deep/blob.bin blob.back
    SameFile blob.bin blob.back
    Mb rm $img /data/deep/blob.bin | Out-Null
    ExpectFail 'not found|no such|does not exist' cat $img /data/deep/blob.bin
    Mb check $img | Out-Null

    Step 'persistence'
    Mb persistence $img /isos/test.iso --size 16M | Out-Null
    $c = Mb cat $img /multiboot/config.json
    Has $c @('"persistence": "/persistence/test.dat"')
    Mb persistence $img /isos/test.iso --remove | Out-Null
    Mb check $img | Out-Null

    Step 'logs'
    $logs = Mb logs $img -n 0
    Has $logs @('\(host: install\)', '\(host: add\)', '\(host: put\)', '\(host: rm\)', '\(host: persistence\)')
    if ($IsWindows) { Has $logs @("host: windows $(Arch $Mb),") }
    Mb logs $img --clear | Out-Null
    $logs = Mb logs $img -n 0
    if ($logs -match '\(host: add\)') { Fail 'logs --clear kept the log' }

    Step 'update keeps the data'
    CatTo $img /multiboot/config.json before.json
    Mb update $img | Out-Null
    CatTo $img /multiboot/config.json after.json
    SameFile before.json after.json
    Has (Mb list $img) @('^/isos/test\.iso')
    Mb check $img | Out-Null

    Step 'install (MBR, FAT32, 512 MiB data partition)'
    $mbr = Blank mbr.img 1024
    Mb install $mbr --yes --seed 2 --mbr --fs fat32 --data-size 512M --label MBTEST | Out-Null
    Has (Mb check $mbr) @('data: FAT32 label "MBTEST"', '^ok')
    Populate $mbr

    Step 'install (4096-byte sectors, no BIOS code)'
    $k4 = Blank 4k.img 1024
    Mb install $k4 --yes --seed 3 --sector-size 4096 --no-bios | Out-Null
    Populate $k4 @('--sector-size', '4096')
    Mb check $k4 --sector-size 4096 | Out-Null

    if (Test-Path (Join-Path $TD secure-boot)) {
        Step 'install --secure-boot'
        $sb = Blank sb.img 1024
        Mb install $sb --yes --seed 4 --secure-boot --efi-dir (Join-Path $TD secure-boot) | Out-Null
        Has (Mb check $sb) @('BOOTX64\.EFI', '^ok')
    }

    Step 'errors'
    $small = Blank small.img 16
    ExpectFail 'small|room|size' install $small --yes
    $plain = Blank plain.img 64
    ExpectFail 'multiboot drive|partition|--any-drive' add $plain (Join-Path $TD tool.efi)
    ExpectFail 'cannot|not found|no such' add $img (Join-Path $Work missing.iso)
    ExpectFail '11|label' install $plain --yes --label WAYTOOLONGLABEL
}

function DeviceMode {
    $vhd = Join-Path $Work disk.vhdx
    "create vdisk file=`"$vhd`" maximum=1024 type=expandable`nattach vdisk" | Out-File -Encoding ascii dp.txt
    diskpart /s dp.txt | Out-Null
    try {
        $num = (Get-DiskImage -ImagePath $vhd | Get-Disk).Number
        $disk = "\\.\PhysicalDrive$num"
        Step "install on $disk"
        Mb install $disk --yes --seed 1 | Out-Null
        Start-Sleep 3
        Get-Partition -DiskNumber $num | Format-Table | Out-Host
        # Windows mounts the new data partition: add locks and dismounts it.
        Step "add, list, check on $disk"
        Populate $disk
        $cfg = Join-Path $Work config.json
        [IO.File]::WriteAllText($cfg, "{ `"timeout`": 5 }`n")
        Mb put $disk $cfg /multiboot/config.json | Out-Null
        CatTo $disk /multiboot/config.json back.json
        SameFile config.json back.json
        Mb check $disk | Out-Null
        Step "update on $disk"
        Mb update $disk | Out-Null
        Mb check $disk | Out-Null
        Has (Mb logs $disk -n 0) @('\(host: update\)')
        Step 'the system disk is refused'
        $sys = (Get-Partition -DriveLetter ($env:SystemDrive.TrimEnd(':'))).DiskNumber
        ExpectFail 'running system' install "\\.\PhysicalDrive$sys" --yes
    } finally {
        Dismount-DiskImage -ImagePath $vhd | Out-Null
    }
}

try {
    if ($Mode -eq 'file') { FileMode } else { DeviceMode }
    Write-Output "`nCLI e2e ($Mode): $script:n steps passed"
} finally {
    Pop-Location
    Remove-Item -Recurse -Force $Work -ErrorAction SilentlyContinue
}
$global:LASTEXITCODE = 0
