# Packs the programs of one release target with the license, documentation
# and an example configuration into an archive a customer can unpack and run
# the server from:
#
#   powershell -ExecutionPolicy Bypass -File tools\package.ps1 [-Target windows-x64]
#       [-BinDir target\release] [-Out release] [-NoBuild]
#
# The archive holds LICENSE.txt (the GNU Affero General Public License,
# version 3), COMMERCIAL-LICENSE.md, bin\saltydb (the server,
# with saltydb.pdb on Windows: the line tables its fault reports name),
# documentation, an example configuration and sbom.cdx.json (the software
# bill of materials: the crates the programs are built from for the target,
# written by tools\sbom.mjs, which needs Node). See docs\installation.md.
#
# -Target is a name from tools\release-targets.psd1 (default: the host's).
# -BinDir is where the target's programs are (default: target\release, built
# first unless -NoBuild). tools\release.ps1 runs the whole pipeline for every
# target (checks, tests, builds, this, checksums).
param([string]$Target, [string]$BinDir, [string]$Out = "release", [switch]$NoBuild)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
Set-Location $root

$onWindows = $env:OS -eq "Windows_NT"
$targets = (Import-PowerShellDataFile "$root/tools/release-targets.psd1").Targets
if (-not $Target) { $Target = ($targets | Where-Object { $_.Os -eq $(if ($onWindows) { "windows" } else { "linux" }) } | Select-Object -First 1).Name }
$t = $targets | Where-Object { $_.Name -eq $Target }
if (-not $t) { throw "unknown target '$Target' (tools/release-targets.psd1 lists: $(($targets | ForEach-Object { $_.Name }) -join ', '))" }

if (-not $BinDir) {
    $BinDir = "target/release"
    if (-not $NoBuild) {
        $cargo = (Get-Command cargo -ErrorAction SilentlyContinue).Source
        if (-not $cargo) { $cargo = Join-Path (Join-Path $HOME ".cargo/bin") $(if ($onWindows) { "cargo.exe" } else { "cargo" }) }
        & $cargo build --release --locked
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    }
}

if (-not (Test-Path "LICENSE.txt")) { throw "LICENSE.txt is missing: every release must carry the license" }

$version = (Select-String -Path "Cargo.toml" -Pattern '^version = "([^"]+)"').Matches[0].Groups[1].Value
$name = "saltydb-$version-$($t.Name)"
$stage = Join-Path $Out $name
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force (Join-Path $stage "bin") | Out-Null
New-Item -ItemType Directory -Force (Join-Path $stage "config") | Out-Null

$suffix = if ($t.Os -eq "windows") { ".exe" } else { "" }
foreach ($program in @("saltydb")) {
    $file = Join-Path $BinDir "$program$suffix"
    if (-not (Test-Path $file)) { throw "$file is missing: the programs of $($t.Name) were not built" }
    Copy-Item $file (Join-Path $stage "bin")
}
# The server's line tables, for the stacks in its fault reports (see
# docs\fault-reports.md): on Windows a file beside the program, which finds
# it there; on Linux they are in the program.
if ($t.Os -eq "windows") {
    $symbols = Join-Path $BinDir "saltydb.pdb"
    if (-not (Test-Path $symbols)) { throw "$symbols is missing: the server of $($t.Name) was built without its line tables" }
    Copy-Item $symbols (Join-Path $stage "bin")
}
Copy-Item "LICENSE.txt" $stage
Copy-Item "COMMERCIAL-LICENSE.md" $stage
# The bill of materials of what was built for this target.
if (-not (Get-Command node -ErrorAction SilentlyContinue)) { throw "node is not installed: tools/sbom.mjs writes the package's bill of materials with it" }
& node "$root/tools/sbom.mjs" --triple $t.Triple --out (Join-Path $stage "sbom.cdx.json")
if ($LASTEXITCODE -ne 0) { throw "tools/sbom.mjs failed for $($t.Name)" }
# The license texts and copyright notices of the open-source components
# linked into the programs: no package without them.
& node "$root/tools/notices.mjs" --triple $t.Triple --out (Join-Path $stage "THIRD-PARTY-NOTICES.txt")
if ($LASTEXITCODE -ne 0) { throw "tools/notices.mjs failed for $($t.Name)" }
Copy-Item "config/saltydb.example.json" (Join-Path $stage "config")
# The documents a user of the server reads, and no others: the repository's
# docs folder also holds what is written for its developers (the roadmap,
# test instructions, design notes and audits), and its README is theirs.
$documents = "installation", "configuration", "multi-tenancy", "rest-api", "mdx", "data-model", "rules", "processes",
    "security", "storage-and-recovery", "fault-reports", "tm1-compatibility"
New-Item -ItemType Directory -Force (Join-Path $stage "docs") | Out-Null
foreach ($d in $documents) {
    $file = "docs/$d.md"
    if (-not (Test-Path $file)) { throw "$file is missing: tools/package.ps1 lists it among the documents of a package" }
    Copy-Item $file (Join-Path $stage "docs")
}
Copy-Item "tools/package/README.md" $stage
Copy-Item "docs/installation.md" (Join-Path $stage "INSTALL.md")

$archive = Join-Path $Out "$name.$($t.Archive)"
if (Test-Path $archive) { Remove-Item -Force $archive }
if ($t.Archive -eq "zip") {
    Compress-Archive -Path $stage -DestinationPath $archive
} elseif ($t.Os -eq "linux" -and $onWindows) {
    # Packed inside a Linux container: the programs keep their execute
    # permission in the archive, which a tar made on Windows would not give.
    $mount = (Resolve-Path $Out).Path
    $debianImage = "debian:12-slim@sha256:734a72b3d6142a71993b4bc580ca01d8ca687f77a2c422d96a961d3376b179bc"
    & docker run --rm -v "${mount}:/out" $debianImage sh -c 'cd /out && chmod 755 "$1"/bin/* && tar -czf "$1.tar.gz" "$1"' _ $name
    if ($LASTEXITCODE -ne 0) { throw "packing $archive in a container failed" }
} else {
    if (-not $onWindows) { & chmod 755 (Join-Path $stage "bin/saltydb") }
    & tar -czf $archive -C $Out $name
    if ($LASTEXITCODE -ne 0) { throw "tar failed for $archive" }
}
Write-Host "packaged $archive"
