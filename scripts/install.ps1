#Requires -Version 5.1
# Engraph installer for Windows.
# Resolves the engraph.exe binary relative to this script's directory
# (matches the release-archive layout), installs it under a per-user prefix,
# and wires Claude Code hooks into settings.json, Codex SessionStart/Stop
# hooks into hooks.json, and, when Pi is present, the Pi extension.
#
# Keep this file ASCII: Windows PowerShell 5.1 reads a script without a byte
# order mark in the ANSI code page, where a UTF-8 dash can end a string.

param(
    [switch]$Pi,    # Install the Pi extension even if Pi is not detected
    [switch]$NoPi   # Do not install it (an installed one is left alone)
)

$ErrorActionPreference = "Stop"

$Binary       = "engraph.exe"
$ClaudeDir    = "$env:USERPROFILE\.claude"
$SettingsFile = "$ClaudeDir\settings.json"
$CodexDir     = if ($env:CODEX_HOME) { $env:CODEX_HOME } else { "$env:USERPROFILE\.codex" }
$CodexHooksFile = "$CodexDir\hooks.json"
$PiDir        = if ($env:PI_CODING_AGENT_DIR) { $env:PI_CODING_AGENT_DIR -replace '^~(?=$|[\\/])', $env:USERPROFILE.Replace('$', '$$') } else { "$env:USERPROFILE\.pi\agent" }

function Write-Info($msg) { Write-Host "==> $msg" -ForegroundColor Cyan }
function Write-Ok($msg)   { Write-Host " OK $msg" -ForegroundColor Green }
function Write-Warn($msg) { Write-Host "WARN $msg" -ForegroundColor Yellow }
function Write-Err($msg)  { Write-Host "ERR $msg" -ForegroundColor Red; exit 1 }

if ($Pi -and $NoPi) { Write-Err "Use -Pi or -NoPi, not both." }

# ConvertFrom-Json -AsHashtable needs PowerShell 6; this also works on 5.1. The
# tables are ordered so that a merge keeps the key order of the user's file.
function ConvertTo-HashtableTree($value) {
    if ($value -is [System.Management.Automation.PSCustomObject]) {
        $table = [ordered]@{}
        foreach ($p in $value.PSObject.Properties) { $table[$p.Name] = ConvertTo-HashtableTree $p.Value }
        return $table
    }
    if ($value -is [array]) {
        $items = @(foreach ($item in $value) { ConvertTo-HashtableTree $item })
        return , $items
    }
    return $value
}

# The settings that the hooks are merged into, as ordered tables. Throws when the
# file cannot be used: a merge into an empty table would discard the user's
# settings.
function Read-Settings($path) {
    if (-not (Test-Path $path)) { return [ordered]@{} }
    $text = Get-Content $path -Raw -Encoding UTF8
    if ([string]::IsNullOrWhiteSpace($text)) { return [ordered]@{} }
    $settings = ConvertTo-HashtableTree (ConvertFrom-Json $text)
    if ($settings -isnot [System.Collections.IDictionary]) { throw "expected a JSON object" }
    if ($settings.Contains("hooks")) {
        $valid = $settings["hooks"] -is [System.Collections.IDictionary]
        if ($valid) {
            foreach ($entries in $settings["hooks"].Values) {
                if ($entries -isnot [array]) { $valid = $false; continue }
                foreach ($entry in $entries) { if ($entry -isnot [System.Collections.IDictionary]) { $valid = $false } }
            }
        }
        if (-not $valid) { throw '"hooks" must be an object of lists of objects' }
    }
    return $settings
}

# -Encoding UTF8 writes a byte order mark on 5.1, which many JSON readers reject.
function Write-Json($path, $value) {
    $json = ($value | ConvertTo-Json -Depth 10) + [Environment]::NewLine
    $fullPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($path)
    [System.IO.File]::WriteAllText($fullPath, $json, (New-Object System.Text.UTF8Encoding $false))
}

# Resolve the script's own directory.
$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path

Write-Info "Engraph installer"
Write-Host ""

# --- Locate binary ---
# Primary: same directory as this script (release archive layout).
# Fallback: ..\target\release relative to the script (running from a source
# checkout without first unzipping a release).
$BinPath = $null
$primary  = Join-Path $ScriptDir $Binary
$fallback = Join-Path $ScriptDir "..\target\release\$Binary"

if (Test-Path $primary) {
    $BinPath = (Resolve-Path $primary).Path
}
elseif (Test-Path $fallback) {
    $BinPath = (Resolve-Path $fallback).Path
}

if (-not $BinPath) {
    Write-Host "Could not find $Binary next to this script ($ScriptDir)."
    Write-Host "Either run this script from an extracted release archive, or build"
    Write-Host "first with: cargo build --release"
    Write-Host ""
    $userPath = Read-Host "Enter the path to $Binary"
    if (Test-Path $userPath) {
        $BinPath = (Resolve-Path $userPath).Path
    }
    else {
        Write-Err "Binary not found at '$userPath'."
    }
}

Write-Ok "Found binary at $BinPath"

# --- Check existing settings ---
# Stop before the first change when a file cannot be used.

$settingsOk = $true
foreach ($file in @($SettingsFile, $CodexHooksFile)) {
    try { $null = Read-Settings $file }
    catch {
        # 5.1 ends a parse error with the whole file, which can hold secrets.
        $reason = $_.Exception.Message -replace '(?s)(\(\d+\)): .*$', '$1'
        Write-Host "Cannot use ${file}: $reason"
        $settingsOk = $false
    }
}
if (-not $settingsOk) {
    Write-Err "Nothing was installed or changed. Fix the file above and run the installer again."
}

# --- Determine install location ---

$DefaultDir = "$env:LOCALAPPDATA\Programs\engraph"
Write-Host ""
$customDir = Read-Host "Install binary to [$DefaultDir]"
if ($customDir) {
    $InstallDir = $customDir
}
else {
    $InstallDir = $DefaultDir
}

if (-not (Test-Path $InstallDir)) {
    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
}

# --- Copy binary ---

Write-Info "Installing $Binary to $InstallDir"

# Delete-then-copy. If the existing binary is mmap'd by a running Claude
# session, Remove-Item will hit a file lock and surface a clear error so the
# user can quit those sessions before retrying -- better than installing a
# half-replaced binary.
$Dest = Join-Path $InstallDir $Binary
if (Test-Path $Dest) {
    Remove-Item $Dest -Force
}
Copy-Item $BinPath $Dest
Write-Ok $Binary

# Check if install dir is on user PATH; offer to add it.
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if ($userPath -notlike "*$InstallDir*") {
    Write-Warn "$InstallDir is not on your PATH"
    $addToPath = Read-Host "Add it to your user PATH? [Y/n]"
    if ($addToPath -ne "n" -and $addToPath -ne "N") {
        [Environment]::SetEnvironmentVariable(
            "Path",
            "$userPath;$InstallDir",
            "User"
        )
        $env:Path = "$env:Path;$InstallDir"
        Write-Ok "Added to user PATH (restart your terminal for it to take effect)"
    }
}

# Build the path the way Claude Code likes -- forward slashes work portably.
$EngraphPath = (Join-Path $InstallDir $Binary) -replace '\\', '/'

# --- Configure Claude Code settings.json ---

Write-Info "Configuring Claude Code hooks"

if (-not (Test-Path $ClaudeDir)) {
    New-Item -ItemType Directory -Path $ClaudeDir -Force | Out-Null
}

$settings = Read-Settings $SettingsFile

# The hooks engraph implements today.
$hooksConfig = [ordered]@{
    "SessionStart" = @(
        [ordered]@{
            matcher = ""
            hooks   = @([ordered]@{ type = "command"; command = "$EngraphPath hook session-start" })
        }
    )
    "PreToolUse" = @(
        [ordered]@{
            matcher = "Bash"
            hooks   = @([ordered]@{ type = "command"; command = "$EngraphPath hook pre-bash" })
        },
        [ordered]@{
            matcher = "Grep"
            hooks   = @([ordered]@{ type = "command"; command = "$EngraphPath hook pre-grep" })
        }
    )
    "PostToolUse" = @(
        [ordered]@{
            matcher = "Read"
            hooks   = @([ordered]@{ type = "command"; command = "$EngraphPath hook post-read" })
        }
        [ordered]@{
            matcher = "Bash"
            hooks   = @([ordered]@{ type = "command"; command = "$EngraphPath hook post-bash" })
        }
    )
    "SessionEnd" = @(
        [ordered]@{
            matcher = ""
            hooks   = @([ordered]@{ type = "command"; command = "$EngraphPath hook session-end" })
        }
    )
}

if (-not $settings.Contains("hooks")) {
    $settings["hooks"] = [ordered]@{}
}

foreach ($event in $hooksConfig.Keys) {
    $newEntries = $hooksConfig[$event]
    if ($settings["hooks"].Contains($event)) {
        # Filter out any pre-existing engraph entry so a re-install replaces
        # rather than duplicates.
        $existing = $settings["hooks"][$event] | Where-Object {
            $hasEngraph = $false
            foreach ($h in $_.hooks) {
                if ($h.command -match "engraph") { $hasEngraph = $true }
            }
            -not $hasEngraph
        }
        if ($null -eq $existing) { $existing = @() }
        if ($existing -isnot [array]) { $existing = @($existing) }
        $settings["hooks"][$event] = @($existing) + $newEntries
    }
    else {
        $settings["hooks"][$event] = $newEntries
    }
}

Write-Json $SettingsFile $settings
Write-Ok "Updated $SettingsFile"

# --- Configure Codex hooks ---

Write-Info "Configuring Codex hooks"

if (-not (Test-Path $CodexDir)) {
    New-Item -ItemType Directory -Path $CodexDir -Force | Out-Null
}

$codexSettings = Read-Settings $CodexHooksFile

$codexHooksConfig = [ordered]@{
    "SessionStart" = @(
        [ordered]@{
            matcher = ""
            hooks   = @([ordered]@{ type = "command"; command = "$EngraphPath hook session-start --client codex" })
        }
    )
    "Stop" = @(
        [ordered]@{
            hooks = @([ordered]@{ type = "command"; command = "$EngraphPath hook session-end" })
        }
    )
}

if (-not $codexSettings.Contains("hooks")) {
    $codexSettings["hooks"] = [ordered]@{}
}

foreach ($event in $codexHooksConfig.Keys) {
    $newEntries = $codexHooksConfig[$event]
    if ($codexSettings["hooks"].Contains($event)) {
        $existing = $codexSettings["hooks"][$event] | Where-Object {
            $hasEngraph = $false
            foreach ($h in $_.hooks) {
                if ($h.command -match "engraph") { $hasEngraph = $true }
            }
            -not $hasEngraph
        }
        if ($null -eq $existing) { $existing = @() }
        if ($existing -isnot [array]) { $existing = @($existing) }
        $codexSettings["hooks"][$event] = @($existing) + $newEntries
    }
    else {
        $codexSettings["hooks"][$event] = $newEntries
    }
}

Write-Json $CodexHooksFile $codexSettings
Write-Ok "Updated $CodexHooksFile"

# --- Install Pi extension ---
# Pi has no hooks file: an extension in its agent directory calls the same
# `engraph hook` commands. Resolve the source like the binary: next to this
# script (release archive layout), else the repo root (source checkout).

Write-Info "Configuring Pi"

$PiExtension = Join-Path $PiDir "extensions\engraph.ts"
$PiInstalled = $false

if ($NoPi) {
    Write-Host "Skipped (-NoPi)."
}
elseif (-not $Pi -and -not (Test-Path $PiDir) -and
    -not (Get-Command pi -CommandType Application -ErrorAction SilentlyContinue)) {
    Write-Host "Pi not found. Install its extension later with: install.ps1 -Pi"
}
else {
    $PiExtensionSrc = @(
        (Join-Path $ScriptDir "integrations\pi\engraph.ts"),
        (Join-Path $ScriptDir "..\integrations\pi\engraph.ts")
    ) | Where-Object { Test-Path $_ } | Select-Object -First 1

    if ($PiExtensionSrc) {
        New-Item -ItemType Directory -Path (Split-Path -Parent $PiExtension) -Force | Out-Null
        # Unlink first: the destination can be a symlink to the source.
        if (Test-Path $PiExtension) { Remove-Item $PiExtension -Force }
        Copy-Item $PiExtensionSrc $PiExtension
        $PiInstalled = $true
        Write-Ok "Wrote $PiExtension"
    }
    else {
        Write-Warn "Could not find integrations\pi\engraph.ts next to the installer; skipping Pi"
    }
}

# True when Pi's settings.json already lists ~/.claude/skills (or the
# engraph-refresh directory in it) under "skills". Only reads the file.
function Test-PiLoadsClaudeSkills {
    try {
        $piSettings = Get-Content (Join-Path $PiDir "settings.json") -Raw -Encoding UTF8 | ConvertFrom-Json
        $skillsDir = [System.IO.Path]::GetFullPath((Join-Path $ClaudeDir "skills"))
        $wanted = @($skillsDir, (Join-Path $skillsDir "engraph-refresh"))
        foreach ($entry in @($piSettings.skills)) {
            # `!` and `-` exclude.
            if ($entry -isnot [string] -or $entry -match '^[!-]') { continue }
            $path = $entry.TrimStart('+')
            if ($path -match '^~([\\/]|$)') { $path = $env:USERPROFILE + $path.Substring(1) }
            # Pi resolves relative entries from its agent directory.
            if (-not [System.IO.Path]::IsPathRooted($path)) { $path = Join-Path $PiDir $path }
            if ($wanted -contains [System.IO.Path]::GetFullPath($path).TrimEnd('\', '/')) { return $true }
        }
    }
    catch { }
    return $false
}

# --- Install memory-capture guidance ---
# The writer commands (remember/bug/save) only get called if Claude is told
# when to call them. Ship a guidance file and import it from CLAUDE.md so the
# guidance loads in every session. engraph becomes the single capture path.

Write-Info "Installing memory-capture guidance"

$EngraphMd = Join-Path $ClaudeDir "engraph.md"
$MemoryImport = "@engraph.md"

# Copy the shipped guidance file rather than emitting it inline, so
# docs/engraph.md stays the single source of truth. Resolve it like the binary:
# next to this script (release archive layout), else ..\docs (source checkout).
$EngraphMdSrc = $null
$mdPrimary  = Join-Path $ScriptDir "engraph.md"
$mdFallback = Join-Path $ScriptDir "..\docs\engraph.md"
if (Test-Path $mdPrimary) {
    $EngraphMdSrc = (Resolve-Path $mdPrimary).Path
}
elseif (Test-Path $mdFallback) {
    $EngraphMdSrc = (Resolve-Path $mdFallback).Path
}

if ($EngraphMdSrc) {
    Copy-Item $EngraphMdSrc $EngraphMd -Force
    Write-Ok "Wrote $EngraphMd (from $EngraphMdSrc)"

    $ClaudeMd = Join-Path $ClaudeDir "CLAUDE.md"
    # The embeddings variant is a superset of engraph.md: importing both would
    # load the shared guidance twice.
    if ((Test-Path $ClaudeMd) -and
        (Select-String -Path $ClaudeMd -Pattern '@engraph-embeddings.md' -SimpleMatch -Quiet)) {
        $MemoryImport = "@engraph-embeddings.md"
        Write-Info "$MemoryImport already imported in $ClaudeMd"
    }
    elseif (-not (Test-Path $ClaudeMd) -or
        -not (Select-String -Path $ClaudeMd -Pattern '@engraph.md' -SimpleMatch -Quiet)) {
        Add-Content -Path $ClaudeMd -Value "`n@engraph.md"
        Write-Ok "Imported @engraph.md in $ClaudeMd"
    }
    else {
        Write-Info "@engraph.md already imported in $ClaudeMd"
    }

    # Refresh the embeddings variant only where it is in use: a lean build has
    # no `recall --hybrid`. Both files ship in the same directory.
    $EmbeddingsMd = Join-Path $ClaudeDir "engraph-embeddings.md"
    $EmbeddingsMdSrc = Join-Path (Split-Path -Parent $EngraphMdSrc) "engraph-embeddings.md"
    if ((Test-Path $EmbeddingsMd) -or $MemoryImport -eq "@engraph-embeddings.md") {
        if (Test-Path $EmbeddingsMdSrc) {
            Copy-Item $EmbeddingsMdSrc $EmbeddingsMd -Force
            Write-Ok "Wrote $EmbeddingsMd (from $EmbeddingsMdSrc)"
        }
        else {
            Write-Warn "Could not find $EmbeddingsMdSrc; $EmbeddingsMd not refreshed"
        }
    }
}
else {
    Write-Warn "Could not find docs/engraph.md next to the installer; skipping memory guidance"
}

# --- Install optional skill(s) ---
# Ship the `engraph-refresh` skill (reindex embeddings + opt-in code-graph
# rebuild) into the user's skill directory, opt-in. Resolve the source like the
# binary/md: next to this script (release archive layout), else ..\skills. Pi
# gets its own copy unless it already loads Claude Code's skills: two copies
# would make it warn about a name collision.
Write-Info "Optional skill for Claude Code and Pi"

$SkillSrc = $null
$skillPrimary  = Join-Path $ScriptDir "skills\engraph-refresh\SKILL.md"
$skillFallback = Join-Path $ScriptDir "..\skills\engraph-refresh\SKILL.md"
if (Test-Path $skillPrimary) {
    $SkillSrc = (Resolve-Path $skillPrimary).Path
}
elseif (Test-Path $skillFallback) {
    $SkillSrc = (Resolve-Path $skillFallback).Path
}

if ($SkillSrc) {
    $runSkill = Read-Host "Install the 'engraph-refresh' skill (reindex embeddings + optional code-graph rebuild)? [y/N]"
    if ($runSkill -eq "y" -or $runSkill -eq "Y" -or $runSkill -eq "yes") {
        $SkillDest = Join-Path $ClaudeDir "skills\engraph-refresh"
        if (-not (Test-Path $SkillDest)) {
            New-Item -ItemType Directory -Path $SkillDest -Force | Out-Null
        }
        Copy-Item $SkillSrc (Join-Path $SkillDest "SKILL.md") -Force
        Write-Ok "Installed skill to $SkillDest"
        if ($PiInstalled) {
            if (Test-PiLoadsClaudeSkills) {
                Write-Info "Pi already loads skills from $ClaudeDir\skills"
            }
            else {
                $PiSkillDest = Join-Path $PiDir "skills\engraph-refresh"
                New-Item -ItemType Directory -Path $PiSkillDest -Force | Out-Null
                Copy-Item $SkillSrc (Join-Path $PiSkillDest "SKILL.md") -Force
                Write-Ok "Installed skill to $PiSkillDest"
            }
        }
    }
    else {
        Write-Host "Skipped. Install later by copying $SkillSrc to $ClaudeDir\skills\"
    }
}
else {
    Write-Warn "Could not find skills\engraph-refresh next to the installer; skipping skill"
}

Write-Host ""
Write-Host "Engraph installed successfully!" -ForegroundColor Green
Write-Host ""
Write-Host "Binary:    $Dest"
Write-Host "Claude:    $SettingsFile"
Write-Host "Codex:     $CodexHooksFile"
if ($PiInstalled) {
    Write-Host "Pi:        $PiExtension (run /reload in open Pi sessions)"
}
Write-Host "Memory:    $(Join-Path $ClaudeDir $MemoryImport.TrimStart('@')) (imported via $MemoryImport)"
Write-Host "Database:  `$env:ENGRAPH_DB_PATH (default: %LOCALAPPDATA%\engraph\engraph.db)"
Write-Host ""
Write-Host "Sanity check:"
Write-Host "  $Dest --version"
Write-Host "  $Dest gain"
Write-Host ""
Write-Host "Next: open Claude Code, Codex, or Pi in any project. Session start will"
Write-Host "auto-inject a brief if there's prior context for that cwd. In Claude and Pi,"
Write-Host "Bash commands matching a wrapper (git log, cargo test, etc.) will be"
Write-Host "silently rewritten to route through 'engraph run'. After"
Write-Host "'engraph index .', Grep on a bareword symbol indexed in the codegraph"
Write-Host "is redirected to 'engraph subgraph <symbol>'."
Write-Host ""
Write-Host "Codegraph features (engraph index / subgraph) need external SCIP"
Write-Host "indexers -- one per language (rust-analyzer, scip-python, scip-go,"
Write-Host "scip-typescript, scip-java). The installer is a bash script, so it"
Write-Host "needs WSL or Git Bash."

$scipInstaller = Join-Path $ScriptDir "install-scip-indexers.sh"
if (Test-Path $scipInstaller) {
    Write-Host ""
    $runScip = Read-Host "Install the SCIP indexers now? (needs WSL or Git Bash) [y/N]"
    if ($runScip -eq "y" -or $runScip -eq "Y" -or $runScip -eq "yes") {
        $bash = Get-Command bash -ErrorAction SilentlyContinue
        if ($bash) {
            & $bash.Source $scipInstaller
        }
        else {
            Write-Warn "No 'bash' found on PATH. Install WSL or Git Bash, then run:"
            Write-Host "  bash `"$scipInstaller`""
        }
    }
    else {
        Write-Host "Skipped. Run later (under WSL or Git Bash) with:"
        Write-Host "  bash `"$scipInstaller`""
    }
}
