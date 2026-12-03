$ErrorActionPreference = 'Stop'

function Write-ProbeValue([string] $Name, $Value) {
    $type = if ($null -eq $Value) { '<null>' } else { $Value.GetType().FullName }
    $count = if ($null -eq $Value) { 0 } else { @($Value).Count }
    '{0} (type={1}, count={2}): {3}' -f $Name, $type, $count, (ConvertTo-Json -InputObject $Value -Compress)
}

function Write-PeMachine([string] $Name, $RawPath) {
    Write-ProbeValue "$Name raw path" $RawPath
    if ($RawPath -isnot [string] -or [string]::IsNullOrWhiteSpace($RawPath)) {
        Write-Warning "Cannot read ${Name}: expected one nonempty path string"
        return
    }
    $path = $RawPath.Trim()
    $reader = $null
    try {
        $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($path))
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
    } catch {
        Write-Warning "Cannot read ${Name}: $($_.Exception.Message)"
    } finally {
        if ($reader) { $reader.Dispose() }
    }
}

function Write-BashTools([string] $Path) {
    $probe = @'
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
    $start = [Diagnostics.ProcessStartInfo]::new($Path)
    $start.UseShellExecute = $false
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    foreach ($argument in @('--noprofile', '--norc', '-e', '-c', $probe)) {
        $start.ArgumentList.Add($argument)
    }
    $process = $null
    try {
        $process = [Diagnostics.Process]::Start($start)
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit(10000)) {
            Write-Warning "Bash probe timed out after 10 seconds: $Path"
            $process.Kill($true)
            return
        }
        if (-not [Threading.Tasks.Task]::WaitAll([Threading.Tasks.Task[]] @($stdout, $stderr), 1000)) {
            Write-Warning "Bash probe exited but did not close its output streams: $Path"
            return
        }
        if ($stderr.Result) { Write-ProbeValue 'Bash stderr' $stderr.Result }
        if ($process.ExitCode -ne 0) { Write-Warning "Bash probe exited with status $($process.ExitCode): $Path" }
        foreach ($line in ($stdout.Result -split "`n")) {
            if ([string]::IsNullOrWhiteSpace($line)) { continue }
            Write-ProbeValue 'Bash stdout line' $line
            $name, $rawPath = $line.Trim() -split "`t", 2
            if ($null -ne $rawPath) { Write-PeMachine "$($name.Trim()) from Bash PATH" $rawPath } else { $name }
        }
    } catch {
        Write-Warning "Cannot run Bash probe: $($_.Exception.Message)"
    } finally {
        if ($process) { $process.Dispose() }
    }
}

try {
    $applications = @(Get-Command bash.exe -CommandType Application -All -ErrorAction SilentlyContinue)
    Write-ProbeValue 'Get-Command bash.exe -All paths' @($applications | ForEach-Object { $_.Source })
    for ($i = 0; $i -lt $applications.Count; $i++) {
        Write-PeMachine "Bash PATH #$($i + 1)" $applications[$i].Source
    }
    if ($applications.Count -eq 0) {
        Write-Warning 'No bash.exe found on PATH'
    } else {
        # Actions searches according to the job PATH. Its Bash step header
        # shows the actual shell path if that step has a different PATH.
        $first = $applications[0].Source
        if ($first -is [string] -and -not [string]::IsNullOrWhiteSpace($first)) {
            "Expected Actions shell: bash on this PATH: $($first.Trim())"
            Write-BashTools $first.Trim()
        } else {
            Write-Warning 'Cannot run Bash probe: first PATH match did not provide one path'
        }
    }
} catch {
    Write-Warning "Cannot inspect Bash on PATH: $($_.Exception.Message)"
}
exit 0
