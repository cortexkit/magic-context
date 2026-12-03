$ErrorActionPreference = 'Stop'

function Write-PeMachine([string] $Name, [string] $Path) {
    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($Path))
    try {
        if ($reader.ReadUInt16() -ne 0x5a4d) { throw "Not a Windows executable: $Path" }
        $reader.BaseStream.Position = 0x3c
        $reader.BaseStream.Position = $reader.ReadUInt32()
        if ($reader.ReadUInt32() -ne 0x00004550) { throw "Missing PE header: $Path" }
        $machine = $reader.ReadUInt16()
        $architecture = switch ($machine) {
            0x8664 { 'x64' }
            0xaa64 { 'ARM64' }
            0x014c { 'x86' }
            default { 'unknown' }
        }
        '{0}: {1} (PE Machine 0x{2:X4}, {3})' -f $Name, $Path, $machine, $architecture
    } finally {
        $reader.Dispose()
    }
}

# The Bash selected by Actions can be a launcher. Inspect what a native child
# of that shell resolves too; that PATH is what Nextest inherited.
$bash = (Get-Command bash.exe -CommandType Application).Source
Write-PeMachine 'Bash from job PATH' $bash
$paths = & $bash --noprofile --norc -e -c @'
printf 'Bash version: %s\n' "$BASH_VERSION"
for tool in bash sh env cygpath; do
    if path=$(type -P "$tool.exe"); then
        path=$(cygpath -aw "$path")
        printf '%s\t%s\n' "$tool" "$path"
    else
        printf '%s not found on Bash PATH\n' "$tool"
    fi
done
'@
if ($LASTEXITCODE -ne 0) { throw "Bash probe exited with status $LASTEXITCODE" }
foreach ($line in $paths) {
    $name, $path = $line -split "`t", 2
    if ($path) { Write-PeMachine "$name from Bash PATH" $path } else { $line }
}
