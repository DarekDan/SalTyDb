# The release pipeline, run by hand whenever a new release is wanted:
#
#   powershell -ExecutionPolicy Bypass -File tools\release.ps1 [-Version 0.9.0-beta.2]
#   pwsh tools/release.ps1 [...]   (PowerShell 7, on Linux or Windows)
#       [-Out release] [-Targets windows-x64,linux-x64] [-SkipTests] [-AllowDirty]
#       [-NoTag] [-NoPush] [-Remote origin] [-NoPgo] [-NoRelease]
#   pwsh tools/release.ps1 -DryRun -BinDir target/debug [-Out ...]
#
# -DryRun checks the pipeline on this host without making a release: the
# programs already built in -BinDir (any profile) are packaged, verified,
# started and checksummed for the targets of this host's system, as steps 5
# to 7 do; no version change, checks, tests, build, tag, push or GitHub
# release. The CI runs it on Linux on every push.
#
# A release is built for every target listed in tools/release-targets.psd1
# (-Targets picks some of them by name). A target for the host's own system
# is built, checked and run natively; a Linux target on Windows is built and
# run in a container, so it needs Docker (Docker Desktop is started when it
# is not running; on Linux the daemon is the system's to start). A Windows
# target is built on Windows only.
#
# Every build takes the versions Cargo.lock names (--locked), as the
# container build does: a Windows and a Linux package of one release are
# built from the same dependencies.
#
# Steps:
#   1. Preconditions: cargo found, LICENSE.txt present, working tree clean
#      (unless -AllowDirty); for the tag, a branch checked out, no tag of
#      the version yet (here or on the remote) and the remote within reach:
#      found out before anything is built.
#   2. -Version: sets the workspace version in Cargo.toml (and Cargo.lock).
#   3. Checks: cargo fmt --check and clippy (a file out of format or a
#      warning stops the release), cargo deny (licenses, advisories,
#      sources) when cargo-deny is installed.
#   4. Tests: cargo test --workspace --release (unless -SkipTests). They
#      run the training program's workloads at a small size, so a workload
#      the sources have broken stops the release here.
#   5. Per target: build its programs and package them with tools\package.ps1
#      (LICENSE.txt, docs, example configuration; a zip or a tar.gz). The
#      build is profile-guided: the training program (crates\saltydb-train)
#      is built instrumented and run, and the programs are built with what
#      it recorded (16% faster on its workloads than a plain build; three
#      builds instead of one). It needs the toolchain's llvm-tools
#      (rustup component add llvm-tools; the Linux build adds it to its
#      container). -NoPgo: a plain build.
#   6. Per target: verify that the archive carries LICENSE.txt, the notices
#      of the open-source components (THIRD-PARTY-NOTICES.txt), the bill of
#      materials (sbom.cdx.json, CycloneDX) and the server, and that the packaged
#      server starts, creates a dimension and gives it back (the Linux
#      programs are run in a container).
#   7. Per target: SHA-256 of the archive in <archive>.sha256.
#   8. Tag and push: tags v<version> (a version change was committed before
#      the builds, so the tag names what was built), and pushes the branch
#      and the tag to the remote (-Remote, origin by default) in one push.
#      -NoPush leaves both here; -NoTag does neither (a version change is
#      then left uncommitted, and put back if the release fails). A release built with
#      -AllowDirty from a tree with changes is not tagged: the tag would not
#      name what was built.
#   9. The release on GitHub: a release of the tag (a prerelease when the
#      version has a suffix such as -beta.2), with the archives and their
#      checksums attached and the version's section of CHANGELOG.md
#      ("## <version>") as its notes. The section and the GitHub CLI (gh)
#      are looked for before anything is built. Only what was pushed is
#      published; -NoRelease leaves it at the tag.
param(
    [switch]$NoRelease,
    [string]$Version,
    [string]$Out = "release",
    [string[]]$Targets,
    [switch]$SkipTests,
    [switch]$AllowDirty,
    [switch]$NoTag,
    [switch]$NoPush,
    [string]$Remote = "origin",
    [switch]$NoPgo,
    # (A check of the pipeline: see above.)
    [switch]$DryRun,
    [string]$BinDir,
    # (Tagging is what the pipeline does: accepted as it was passed before.)
    [switch]$Tag
)

$ErrorActionPreference = "Stop"
if ($DryRun) {
    if (-not $BinDir) { throw "-DryRun packages programs already built: name their folder with -BinDir" }
    if ($Version) { throw "-DryRun leaves the version as it is: no -Version" }
    if (-not (Test-Path $BinDir)) { throw "-BinDir $BinDir does not exist" }
    $BinDir = (Resolve-Path $BinDir).Path
    $SkipTests = $true; $NoTag = $true; $NoPush = $true; $NoRelease = $true; $NoPgo = $true; $AllowDirty = $true
} elseif ($BinDir) {
    throw "-BinDir is for -DryRun: a release builds its programs"
}
$root = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
Set-Location $root

function Step($text) { Write-Host "`n==> $text" -ForegroundColor Cyan }
function Run($what) {
    if ($LASTEXITCODE -ne 0) { throw "$what failed (exit $LASTEXITCODE)" }
}

# --- 1. Preconditions ------------------------------------------------------
Step "Preconditions"
$onWindows = $env:OS -eq "Windows_NT"
# (A program of this machine: .exe on Windows. Temporary files where the system keeps them.)
$exe = if ($onWindows) { ".exe" } else { "" }
$temp = [IO.Path]::GetTempPath()
$cargo = (Get-Command cargo -ErrorAction SilentlyContinue).Source
if (-not $cargo) { $cargo = Join-Path (Join-Path $HOME ".cargo/bin") "cargo$exe" }
if (-not (Test-Path $cargo)) { throw "cargo not found on PATH or in ~/.cargo/bin" }
$env:PATH = "$(Split-Path -Parent $cargo)$([IO.Path]::PathSeparator)$env:PATH"
if (-not (Test-Path "LICENSE.txt")) { throw "LICENSE.txt is missing: every release must carry the license" }
$listed = (Import-PowerShellDataFile (Join-Path $root "tools/release-targets.psd1")).Targets
if ($Targets) {
    $Targets = $Targets | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ }
    $unknown = $Targets | Where-Object { $name = $_; -not ($listed | Where-Object { $_.Name -eq $name }) }
    if ($unknown) { throw "unknown target(s) $($unknown -join ', ') (tools\release-targets.psd1 lists: $(($listed | ForEach-Object { $_.Name }) -join ', '))" }
    $listed = $listed | Where-Object { $Targets -contains $_.Name }
}
if ($DryRun) {
    # (Programs built here run here: a target of another system is built in
    # a container or on that system, which a dry run does not do.)
    $native = { ($_.Os -eq "windows") -eq $onWindows }
    if ($Targets) {
        $foreign = $listed | Where-Object { -not (& $native) }
        if ($foreign) { throw "a dry run checks the targets of this host's system only, not $(($foreign | ForEach-Object { $_.Name }) -join ', ')" }
    }
    $listed = $listed | Where-Object $native
}
if (-not $listed) { throw "no target to build" }
# The tool that merges profiles, for a profile-guided build of a target
# built here: found now, not after the tests.
$profdata = $null
if (-not $NoPgo -and ($listed | Where-Object { ($_.Os -eq "windows") -eq $onWindows })) {
    $sysroot = (& (Join-Path (Split-Path -Parent $cargo) "rustc") --print sysroot)
    $profdata = Get-ChildItem -Path (Join-Path $sysroot "lib/rustlib") -Recurse -Filter "llvm-profdata*" -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $profdata) { throw "llvm-profdata was not found in the toolchain: run 'rustup component add llvm-tools', or pass -NoPgo for a plain build" }
    $profdata = $profdata.FullName
}
Write-Host "targets: $(($listed | ForEach-Object { $_.Name }) -join ', ')"
# The crates of every target, as Cargo.lock names them, before anything is
# built: a target's bill of materials is made from them without the network
# (after an update of the dependencies a Linux package stopped there, an
# hour in, for a crate only Linux uses).
foreach ($t in $listed) {
    & $cargo fetch --locked --target $t.Triple
    if ($LASTEXITCODE -ne 0) { throw "cargo fetch failed for $($t.Triple) (exit $LASTEXITCODE)" }
}

# Docker, for the targets built in a container: the daemon is started when
# it is installed and not running.
function Ensure-Docker {
    if (-not (Get-Command docker -ErrorAction SilentlyContinue)) { throw "docker is not installed: the Linux targets are built in a container" }
    # (Windows PowerShell turns a native program's stderr into an error, which
    # "Stop" makes fatal: the stopped daemon's answer must not end the release.)
    $ErrorActionPreference = "Continue"
    # Running once the daemon names its version: while Docker Desktop starts,
    # `docker info` exits 0 with an empty server version (the release went on
    # 3 s into a start and would have failed at its first container build).
    $running = {
        $v = & docker info --format "{{.ServerVersion}}" 2>$null
        $ok = $LASTEXITCODE -eq 0 -and "$v".Trim() -match '^\d+\.'
        $global:LASTEXITCODE = 0
        $ok
    }
    if (& $running) { return }
    # (Elsewhere the daemon is the system's service: started by its owner.)
    if (-not $onWindows) { throw "the Docker daemon is not running: start it (sudo systemctl start docker)" }
    Write-Host "the Docker daemon is not running: starting it"
    # (Not waited for: it can hang on a Docker Desktop that failed to start,
    # where the deadline below gives up instead.)
    Start-Process docker -ArgumentList "desktop", "start" -WindowStyle Hidden
    $deadline = (Get-Date).AddMinutes(3)
    do {
        Start-Sleep -Seconds 2
        if (& $running) { return }
    } while ((Get-Date) -lt $deadline)
    throw "the Docker daemon did not start"
}
$dirty = git status --porcelain
if ($dirty -and -not $AllowDirty) {
    throw "the working tree has uncommitted changes (commit them, or pass -AllowDirty):`n$($dirty -join "`n")"
}
$tagging = -not $NoTag
if ($tagging -and $dirty) {
    Write-Host "the working tree has changes: this release is not tagged or pushed" -ForegroundColor Yellow
    $tagging = $false
}
$pushing = $tagging -and -not $NoPush
$branch = (git rev-parse --abbrev-ref HEAD)
if ($pushing -and $branch -eq "HEAD") { throw "no branch is checked out: check one out, or pass -NoPush" }

# --- 2. Version ------------------------------------------------------------
$current = (Select-String -Path "Cargo.toml" -Pattern '^version = "([^"]+)"').Matches[0].Groups[1].Value
$bumped = $false
# The release's notes, before the version is changed or anything is built.
$publishing = $pushing -and -not $NoRelease
$notes = $null
if ($publishing) {
    if (-not (Get-Command gh -ErrorAction SilentlyContinue)) { throw "gh (the GitHub CLI) is not found: install it, or pass -NoRelease" }
    $wanted = if ($Version) { $Version } else { $current }
    $log = [IO.File]::ReadAllText("$root/CHANGELOG.md")
    $section = [regex]::Match($log, '(?ms)^## ' + [regex]::Escape($wanted) + '[ \t]*\r?\n(.*?)(?=^## |\z)')
    if ($section.Success) { $notes = $section.Groups[1].Value.Trim() }
    if (-not $notes) { throw "CHANGELOG.md has no section '## $wanted' with what changed: write it (and commit), or pass -NoRelease" }
}
if ($Version -and $Version -ne $current) {
    Step "Version $current -> $Version"
    if ($Version -notmatch '^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$') { throw "'$Version' is not a semantic version" }
    $text = [IO.File]::ReadAllText("$root/Cargo.toml")
    $text = [regex]::new('(?m)^version = "[^"]+"').Replace($text, "version = `"$Version`"", 1)
    [IO.File]::WriteAllText("$root/Cargo.toml", $text)
    & $cargo update --workspace --offline; Run "cargo update"
    $bumped = $true
    if ($tagging) {
        # Committed now, not after the builds: the tag then names the tree
        # that was built, whatever happens in the hour of building.
        git add Cargo.toml Cargo.lock; Run "git add"
        git commit -q -m "Version $Version"; Run "git commit"
        $committed = $true
    }
} else {
    $Version = $current
}
# A version change that is not committed is put back if the release stops.
trap {
    if ($bumped -and -not $committed) {
        git checkout -- Cargo.toml Cargo.lock 2>$null
        Write-Host "the version change in Cargo.toml and Cargo.lock was put back" -ForegroundColor Yellow
    }
    break
}
Write-Host "releasing $Version"
if ($tagging) {
    # Whether the tag can be made and pushed, before an hour of building.
    git rev-parse -q --verify "refs/tags/v$Version" | Out-Null
    if ($LASTEXITCODE -eq 0) { throw "the tag v$Version exists already: release another version (-Version), or pass -NoTag" }
    if ($pushing) {
        # (Exit 2: the remote answered and has no such tag. What git says of
        # a remote it cannot reach arrives as an error here.)
        $asked = 1
        try { git ls-remote --exit-code --tags $Remote "refs/tags/v$Version" 2>$null | Out-Null; $asked = $LASTEXITCODE } catch { Write-Host $_.Exception.Message -ForegroundColor Yellow }
        if ($asked -eq 0) { throw "the tag v$Version is on $Remote already: release another version (-Version)" }
        if ($asked -ne 2) { throw "$Remote cannot be reached (git ls-remote): fix that, or pass -NoPush" }
    }
    $global:LASTEXITCODE = 0
}

# --- 3. Checks -------------------------------------------------------------
# (The workspace is in rustfmt's format and clippy reports nothing on it:
# either no longer being so stops the release, as it stops the CI.)
if ($DryRun) {
    Write-Host "`nchecks skipped (-DryRun)" -ForegroundColor Yellow
} else {
    Step "Formatting"
    $unformatted = & $cargo fmt --all -- --check -l 2>$null
    $global:LASTEXITCODE = 0
    if ($unformatted) { $unformatted | Select-Object -First 20 | Out-Host; throw "$(@($unformatted).Count) files are not in rustfmt's format (cargo fmt --all)" }
    Step "Clippy"
    $lint = Join-Path $temp "saltydb-release-clippy.txt"
    $clippy = Start-Process -FilePath $cargo -ArgumentList "clippy --workspace --all-targets --release" -NoNewWindow -Wait -PassThru `
        -RedirectStandardError $lint -RedirectStandardOutput "$lint.out"
    if ($clippy.ExitCode -ne 0) { Get-Content $lint | Select-Object -Last 60; throw "cargo clippy failed (exit $($clippy.ExitCode))" }
    $warnings = @(Select-String -Path $lint -Pattern '^warning: ' | Where-Object { $_.Line -notmatch 'generated \d+ warning' }).Count
    if ($warnings) { Get-Content $lint | Select-Object -Last 60; throw "$warnings clippy warnings (see $lint)" }
    $global:LASTEXITCODE = 0
    if (Get-Command cargo-deny -ErrorAction SilentlyContinue) {
        Step "Dependencies: licenses, advisories, sources"
        & $cargo deny check; Run "cargo deny"
    } else {
        # (Loud, and in the summary a reader of the output sees last; the CI
        # runs the check on every push.)
        Write-Host "cargo-deny is not installed: the dependency checks were NOT run (cargo install cargo-deny)" -ForegroundColor Red
    }
}

# --- 4. Tests --------------------------------------------------------------
if ($SkipTests) {
    Write-Host "`ntests skipped (-SkipTests)" -ForegroundColor Yellow
} else {
    Step "Tests"
    & $cargo test --workspace --release --locked; Run "cargo test"
}

# --- 5 to 7. Per target: build, package, verify, checksum ---------------------
New-Item -ItemType Directory -Force $Out | Out-Null
$source = [IO.File]::ReadAllText("$root/LICENSE.txt")
if ($source -notmatch 'GNU AFFERO GENERAL PUBLIC LICENSE' -or $source -notmatch 'Version 3, 19 November 2007') { throw "LICENSE.txt is not the GNU Affero General Public License, version 3" }
if (-not (Test-Path "COMMERCIAL-LICENSE.md")) { throw "COMMERCIAL-LICENSE.md is missing: a release says where the commercial licence is offered" }
$programs = @("saltydb")

# Builds a target's programs; gives the folder they are in.
function Build-Target($t) {
    if ($DryRun) { return $BinDir }
    $native = ($t.Os -eq "windows") -eq $onWindows
    if ($native) {
        if ($NoPgo) {
            & $cargo build --release --locked; Run "cargo build"
            return (Join-Path $root "target/release")
        }
        # Profile-guided: the training program instrumented and run, then
        # the programs with what it recorded (builds of their own beside
        # the tests': the flags differ).
        $pgo = Join-Path $root "target/pgo"
        $data = Join-Path $pgo "data"
        if (Test-Path $data) { Remove-Item -Recurse -Force $data }
        New-Item -ItemType Directory -Force $data | Out-Null
        $flags = $env:RUSTFLAGS
        # What every build of a release is given beside its profile flag:
        # RUSTFLAGS in the environment replaces the flags .cargo/config.toml
        # sets, so the C runtime is linked in here too (built with the
        # profile flag alone, a Windows release asked for vcruntime140.dll
        # on the machine it was installed on), and the paths of this
        # machine are kept out of the programs and their symbols (the
        # symbols of a release named the builder's user folder).
        $always = @()
        if ($t.Triple -like "*windows-msvc") { $always += "-Ctarget-feature=+crt-static" }
        $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME ".cargo" }
        $rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $HOME ".rustup" }
        $maps = @(@($root, "/saltydb"), @($cargoHome, "/cargo"), @($rustupHome, "/rustup"))
        # What the compiler flags do not reach (the C sources a crate
        # compiles, the files the linker is handed) is named by the folders
        # the toolchain is found under: on Windows those are reached through
        # links in a folder that names no user, for the builds of a release.
        # (A test build's symbols named the user folder 88 times with the
        # flags alone, 12 times through the links: the linker's own
        # arguments.) Where the links cannot be made, the flags alone.
        $homes = @{ CARGO_HOME = $env:CARGO_HOME; RUSTUP_HOME = $env:RUSTUP_HOME }
        $through = $null
        if ($onWindows -and $env:ProgramData) {
            try {
                $neutral = Join-Path $env:ProgramData "saltydb-build"
                New-Item -ItemType Directory -Force $neutral | Out-Null
                foreach ($link in @(@("cargo", $cargoHome), @("rustup", $rustupHome))) {
                    $at = Join-Path $neutral $link[0]
                    $is = Get-Item $at -ErrorAction SilentlyContinue
                    if ($is -and @($is.Target)[0] -ne $link[1]) { $is.Delete(); $is = $null }
                    if (-not $is) { New-Item -ItemType Junction -Path $at -Target $link[1] | Out-Null }
                }
                $through = $neutral
                $maps += @(@((Join-Path $neutral "cargo"), "/cargo"), @((Join-Path $neutral "rustup"), "/rustup"))
            } catch {
                Write-Host "  (no links under $env:ProgramData: $($_.Exception.Message))"
            }
        }
        foreach ($map in $maps) {
            # (A flag ends at a space: a folder with one is left as it is.)
            if ($map[0] -notmatch '\s') { $always += "--remap-path-prefix=$($map[0])=$($map[1])" }
        }
        $always = $always -join " "
        try {
            if ($through) {
                $env:CARGO_HOME = Join-Path $through "cargo"
                $env:RUSTUP_HOME = Join-Path $through "rustup"
            }
            Step "Build $($t.Name): the training program, instrumented"
            $env:RUSTFLAGS = "$always -Cprofile-generate=$($data -replace '\\', '/')"
            & $cargo build --release --locked -p saltydb-train --target-dir (Join-Path $pgo "gen"); Run "cargo build (instrumented)"
            $env:RUSTFLAGS = $flags
            Step "Build $($t.Name): the training run"
            # (To the screen: what a function prints is what it gives back.)
            & (Join-Path $pgo "gen/release/saltydb-train$exe") | Out-Host; Run "saltydb-train"
            $merged = Join-Path $data "merged.profdata"
            & $profdata merge -o $merged $data; Run "llvm-profdata merge"
            Step "Build $($t.Name): the programs, with the profile"
            $env:RUSTFLAGS = "$always -Cprofile-use=$($merged -replace '\\', '/')"
            & $cargo build --release --locked -p saltydb-server --target-dir (Join-Path $pgo "use"); Run "cargo build (profile-guided)"
        } finally {
            $env:RUSTFLAGS = $flags
            $env:CARGO_HOME = $homes.CARGO_HOME
            $env:RUSTUP_HOME = $homes.RUSTUP_HOME
        }
        return (Join-Path $pgo "use/release")
    }
    if ($t.Os -eq "linux") {
        # In a container, from the repository's Dockerfile: its "binaries"
        # stage holds the server.
        Ensure-Docker
        $bin = Join-Path (Resolve-Path $Out).Path ".bin-$($t.Name)"
        if (Test-Path $bin) { Remove-Item -Recurse -Force $bin }
        $guided = if ($NoPgo) { "0" } else { "1" }
        & docker build --target binaries --build-arg "PGO=$guided" --output "type=local,dest=$bin" $root; Run "docker build ($($t.Name))"
        return $bin
    }
    throw "$($t.Name) cannot be built on this system: a $($t.Os) target is built on $($t.Os)"
}

# The names of the entries of an archive, with forward slashes.
function Archive-Entries($t, $archive) {
    if ($t.Archive -eq "zip") {
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $zip = [IO.Compression.ZipFile]::OpenRead((Resolve-Path $archive))
        try { return $zip.Entries | ForEach-Object { $_.FullName -replace '\\', '/' } } finally { $zip.Dispose() }
    }
    $names = & tar -tzf $archive; Run "tar -t"
    return $names | ForEach-Object { $_.TrimEnd('/') }
}

# Removes a container, there or not. (Windows PowerShell turns what docker
# writes to stderr into a stopping error while ErrorActionPreference is Stop.)
function Remove-Container($name) {
    $ErrorActionPreference = "Continue"
    & docker rm -f $name 2>&1 | Out-Null
    $global:LASTEXITCODE = 0
}

# Starts the packaged server on a port of its own with a database in a
# temporary folder, creates a dimension, reads it back and stops the server:
# the programs that ship are run, not only the tests' build.
function Smoke-Server($t, $stage) {
    $work = Join-Path $temp "saltydb-release-smoke"
    if (Test-Path $work) { Remove-Item -Recurse -Force $work }
    New-Item -ItemType Directory -Force $work | Out-Null
    $port = Get-Random -Minimum 20000 -Maximum 30000
    # (The target is this machine's system: the server runs here, not in a container.)
    $here = ($t.Os -eq "windows") -eq $onWindows
    $inside = if ($here) { ($work -replace '\\', '/') } else { "/work" }
    $config = @{
        Server = @{ BindAddress = $(if ($here) { "127.0.0.1" } else { "0.0.0.0" }); Port = $port; AllowUnauthenticatedAccess = $true }
        Logging = @{ Directory = "$inside/logs"; Level = "warn"; Console = $false }
        Databases = @(@{ Name = "Smoke"; Storage = @{ DataDirectory = "$inside/data"; SyncMode = "Never" } })
    } | ConvertTo-Json -Depth 5
    [IO.File]::WriteAllText((Join-Path $work "saltydb.json"), $config)
    if ($here) {
        # (A window style is Windows' alone.)
        $hidden = if ($onWindows) { @{ WindowStyle = "Hidden" } } else { @{} }
        $server = Start-Process -FilePath (Join-Path $stage "bin/saltydb$exe") -ArgumentList "--config", "$inside/saltydb.json" -PassThru @hidden
    } else {
        # A Linux server runs in a container that has what it links against
        # (the image the Dockerfile builds).
        Ensure-Docker
        & docker build -q -t saltydb:release-check $root | Out-Null; Run "docker build (image)"
        $mount = (Resolve-Path $stage).Path
        $name = "saltydb-release-smoke"
        Remove-Container $name
        & docker run -d --name $name -p "127.0.0.1:$($port):$($port)" -v "$($mount):/pkg" -v "$($work):/work" --entrypoint /pkg/bin/saltydb saltydb:release-check --config /work/saltydb.json | Out-Null
        Run "docker run (packaged server)"
    }
    try {
        $base = "http://127.0.0.1:$port/api/v1"
        $up = $false
        foreach ($i in 1..60) {
            try { Invoke-RestMethod "$base/Configuration?`$select=ServerName" -TimeoutSec 2 | Out-Null; $up = $true; break } catch { Start-Sleep -Milliseconds 500 }
        }
        if (-not $up) { throw "the packaged server of $($t.Name) did not answer within 30 s" }
        $dimension = @{ Name = "Smoke Test"; Hierarchies = @(@{ Name = "Smoke Test"; Elements = @(@{ Name = "a" }, @{ Name = "b" }) }) } | ConvertTo-Json -Depth 5
        Invoke-RestMethod -Method Post "$base/Dimensions" -ContentType "application/json" -Body $dimension | Out-Null
        $back = Invoke-RestMethod "$base/Dimensions('Smoke%20Test')/Hierarchies('Smoke%20Test')/Elements?`$select=Name"
        if (@($back.value).Count -ne 2) { throw "the packaged server of $($t.Name) gave back $(@($back.value).Count) elements of 2" }
        Write-Host "the packaged server starts, creates a dimension and gives it back"
    } finally {
        if ($here) { Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue }
        else { Remove-Container saltydb-release-smoke }
        $global:LASTEXITCODE = 0
    }
}

$made = @()
foreach ($t in $listed) {
    Step "Build $($t.Name) ($($t.Triple))"
    $bin = Build-Target $t
    Step "Package $($t.Name)"
    & "$root/tools/package.ps1" -Target $t.Name -BinDir $bin -Out $Out
    $name = "saltydb-$Version-$($t.Name)"
    $archive = Join-Path $Out "$name.$($t.Archive)"
    if (-not (Test-Path $archive)) { throw "$archive was not produced" }

    Step "Verify $($t.Name)"
    $suffix = if ($t.Os -eq "windows") { ".exe" } else { "" }
    $entries = Archive-Entries $t $archive
    $symbols = if ($t.Os -eq "windows") { @("bin/saltydb.pdb") } else { @() }
    foreach ($need in @("LICENSE.txt", "COMMERCIAL-LICENSE.md", "THIRD-PARTY-NOTICES.txt", "INSTALL.md", "sbom.cdx.json") + ($programs | ForEach-Object { "bin/$_$suffix" }) + $symbols) {
        if ($entries -notcontains "$name/$need") { throw "$archive is missing $need" }
    }
    $stage = Join-Path $Out $name
    $packaged = [IO.File]::ReadAllText((Join-Path (Resolve-Path $stage).Path "LICENSE.txt"))
    if ($packaged -ne $source) { throw "the packaged LICENSE.txt differs from the repository's" }
    Write-Host "license present in the archive"
    Smoke-Server $t $stage

    $hash = (Get-FileHash -Algorithm SHA256 $archive).Hash.ToLower()
    "$hash  $name.$($t.Archive)" | Out-File -Encoding ascii "$archive.sha256"
    Write-Host "$hash  $name.$($t.Archive)"
    $made += $archive
    $global:LASTEXITCODE = 0
}

# --- 8. Tag and push ---------------------------------------------------------
if ($tagging) {
    Step "Tag v$Version"
    git tag -a "v$Version" -m "SalTyDB $Version"; Run "git tag"
    if ($pushing) {
        Step "Push $branch and v$Version to $Remote"
        # (Both or neither.)
        git push --atomic $Remote $branch "refs/tags/v$Version"
        if ($LASTEXITCODE -ne 0) {
            throw "git push failed (exit $LASTEXITCODE): the release is built and tagged here; push with 'git push --atomic $Remote $branch refs/tags/v$Version'"
        }
        Write-Host "pushed $branch and v$Version to $Remote"
    } else {
        Write-Host "tagged v$Version (not pushed: -NoPush)"
    }
} elseif ($bumped) {
    Write-Host "the version change in Cargo.toml and Cargo.lock is not committed" -ForegroundColor Yellow
}

# --- 9. The release on GitHub ------------------------------------------------
if ($publishing) {
    Step "GitHub release v$Version"
    $notesFile = Join-Path ([IO.Path]::GetTempPath()) "saltydb-release-notes-$Version.md"
    [IO.File]::WriteAllText($notesFile, $notes)
    $files = @()
    foreach ($archive in $made) { $files += "$archive"; $files += "$archive.sha256" }
    $flags = @("--title", "SalTyDB $Version", "--notes-file", $notesFile, "--verify-tag")
    if ($Version -match '-') { $flags += "--prerelease" }
    gh release create "v$Version" @files @flags
    if ($LASTEXITCODE -ne 0) {
        throw "gh release create failed (exit $LASTEXITCODE): the release is built, tagged and pushed; publish it with 'gh release create v$Version <archives> --notes-file $notesFile'"
    }
    Remove-Item $notesFile
}

if ($DryRun) {
    Write-Host "`nDry run of $Version passed (nothing tagged, pushed or published):" -ForegroundColor Green
} else {
    Write-Host "`nRelease $Version ready:" -ForegroundColor Green
}
foreach ($archive in $made) {
    Write-Host "  $(Resolve-Path $archive)"
    Write-Host "  $(Resolve-Path "$archive.sha256")"
}
