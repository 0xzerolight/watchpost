# watchpost installer (Windows)
# Usage: irm https://raw.githubusercontent.com/0xzerolight/watchpost/main/scripts/install.ps1 | iex
#
# SUPPLY-CHAIN NOTE: this downloads and runs code from a mutable branch, and
# fetches compose.prod.yml (which names the container image) from the same ref.
# A repo compromise or a MITM proxy means arbitrary code runs as you. To reduce
# that trust, read this script first, or pin a release tag:
#   $env:WATCHPOST_REF = 'vX.Y.Z'; irm https://raw.githubusercontent.com/0xzerolight/watchpost/vX.Y.Z/scripts/install.ps1 | iex
# That pins the script, the compose file and the image, which is saved as
# WATCHPOST_VERSION in .env. The compose files up to v1.5.0 always run the
# "latest" image. A commit SHA has no image of its own: set
# $env:WATCHPOST_VERSION = 'X.Y.Z' next to it.
#
# No token prompt: watchpost asks for one in the browser, so a personal access
# token never has to pass through a terminal or a file.

# A script block, left with `return`: under `irm | iex` this text runs in the
# caller's own session, where `exit` would close the window before the message
# could be read and $ErrorActionPreference would stay changed.
& {
    $ErrorActionPreference = 'Stop'

    $Repo   = '0xzerolight/watchpost'
    $Branch = if ($env:WATCHPOST_REF)       { $env:WATCHPOST_REF }       else { 'main' }
    $Dir    = if ($env:WATCHPOST_DIR)       { $env:WATCHPOST_DIR }       else { Join-Path $HOME 'watchpost' }
    # The image tag to run: the one asked for, or the release WATCHPOST_REF names.
    # Published image tags have no "v". Empty leaves .env as it is.
    $Version = if ($env:WATCHPOST_VERSION) { $env:WATCHPOST_VERSION }
               elseif ($Branch -cmatch '^v([0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?)$') { $Matches[1] }
    # The port on this machine. Deliberately not WATCHPOST_PORT: that is the port
    # the binary binds inside the container, which the compose mapping fixes at
    # 8080. See compose.prod.yml. Unset, a re-run keeps the port the previous run
    # saved.
    $envFile   = Join-Path $Dir '.env'
    $savedPort = if (Test-Path $envFile) {
        Get-Content $envFile |
            ForEach-Object { if ($_ -match '^WATCHPOST_HOST_PORT=["'']?(\d+)') { $Matches[1] } } |
            Select-Object -Last 1
    }
    $Port   = if ($env:WATCHPOST_HOST_PORT) { $env:WATCHPOST_HOST_PORT }
              elseif ($savedPort)           { $savedPort }
              else                          { '8080' }

    function Write-Info  { param($m) Write-Host "[+] $m" -ForegroundColor Green }
    function Write-Warn  { param($m) Write-Host "[!] $m" -ForegroundColor Yellow }
    function Write-Fail  { param($m) Write-Host "[x] $m" -ForegroundColor Red }

    # --- Prerequisites ---
    # The exit code is the check, not the output: a missing `docker` raises, but a
    # Docker without the Compose plugin only exits non-zero.
    try {
        $null = & docker compose version 2>&1
        if ($LASTEXITCODE -ne 0) { throw }
    } catch {
        Write-Fail 'Docker with the Compose plugin is required but was not found.'
        Write-Host ''
        Write-Host '  Install Docker Desktop: https://www.docker.com/products/docker-desktop/'
        Write-Host '  Make sure it is running, then re-run this script.'
        return
    }

    # `docker compose version` succeeds without a daemon; `docker info` does not.
    # 'Continue' because it can print warnings on stderr and still succeed, and
    # Windows PowerShell turns redirected stderr into an error under 'Stop'.
    $reachable = & {
        $ErrorActionPreference = 'Continue'
        docker info 2>&1 | Out-Null
        $LASTEXITCODE -eq 0
    }
    if (-not $reachable) {
        Write-Fail 'Docker is installed but not reachable.'
        Write-Host ''
        Write-Host '  Start Docker Desktop, wait until it is running, then re-run this script.'
        return
    }

    $composeVersion = (docker compose version 2>&1) | Select-Object -First 1
    Write-Info "Docker found: $composeVersion"

    # --- Install directory ---
    Write-Info "Installing to $Dir"
    New-Item -ItemType Directory -Force -Path (Join-Path $Dir 'data') | Out-Null

    # --- Compose file ---
    $composeUrl = "https://raw.githubusercontent.com/$Repo/$Branch/compose.prod.yml"
    Write-Info 'Downloading docker-compose.yml...'
    $composeFile = Join-Path $Dir 'docker-compose.yml'
    Invoke-WebRequest -Uri $composeUrl -OutFile "$composeFile.new" -UseBasicParsing
    if ((Test-Path $composeFile) -and
        (Get-FileHash $composeFile).Hash -ne (Get-FileHash "$composeFile.new").Hash) {
        Copy-Item $composeFile "$composeFile.bak" -Force
        Write-Warn "Replaced a docker-compose.yml that differed. The old one is $composeFile.bak"
    }
    Move-Item "$composeFile.new" $composeFile -Force

    # No PUID/PGID here. Docker Desktop on Windows does not map host uids onto bind
    # mounts the way a Linux host does, so writing them would be cargo cult — the
    # image's defaults are what the volume ends up owned by either way.
    #
    # Upserted rather than written, so a re-run never truncates vars the user added
    # by hand (a WATCHPOST_TZ, a token).
    $written = @("WATCHPOST_HOST_PORT=$Port")
    $replace = '^WATCHPOST_HOST_PORT='
    # The compose files up to v1.5.0 name the "latest" image outright. A pin saved
    # next to one would do nothing now and move the image on a later run.
    $canPin = Select-String -Path $composeFile -Pattern 'WATCHPOST_VERSION' -Quiet
    if ($Version -and $canPin) {
        $written += "WATCHPOST_VERSION=$Version"
        $replace = '^WATCHPOST_(HOST_PORT|VERSION)='
    }
    # The @() wraps the whole `if`: an array leaving an `if` block is unrolled, so a
    # .env with one other line came back as a string and the port was glued onto it.
    $lines = @(if (Test-Path $envFile) {
        Get-Content $envFile | Where-Object { $_ -notmatch $replace }
    })
    Set-Content -Path $envFile -Value ($lines + $written)

    # Read back rather than taken from $Version: a pin from an earlier run holds
    # until it is removed, so say that it is there.
    $pinned = Get-Content $envFile |
        ForEach-Object { if ($_ -match '^WATCHPOST_VERSION=["'']?([0-9A-Za-z_.-]+)') { $Matches[1] } } |
        Select-Object -Last 1
    if ($pinned -eq 'latest') { $pinned = $null }
    if ($canPin) {
        if ($pinned) {
            Write-Info "The image is pinned to $pinned. To follow the latest one, remove WATCHPOST_VERSION from $envFile"
        }
    } else {
        if ($Version) {
            Write-Warn "The compose file at $Branch cannot pin the image: this runs the latest one, not $Version."
        }
        if ($pinned) {
            Write-Warn "The $pinned saved in $envFile has no effect with the compose file at $Branch, but a later install can bring it back. To prevent that, remove WATCHPOST_VERSION from the file."
        }
    }

    # --- Pull and start ---
    # Compose prefers the session's value to the .env just reported on. Not put
    # back afterwards: this session outlives the script, and so would the override.
    Remove-Item Env:WATCHPOST_VERSION -ErrorAction SilentlyContinue
    Push-Location $Dir
    try {
        Write-Info 'Pulling the image...'
        docker compose pull
        if ($LASTEXITCODE -ne 0) {
            Write-Fail "Could not pull the image (ghcr.io/$Repo)."
            Write-Host ''
            Write-Host '  Most likely it is not publicly accessible, or ghcr.io is unreachable.'
            Write-Host '  - Check your network and that https://ghcr.io responds.'
            Write-Host '  - Maintainers: confirm the GHCR package visibility is set to Public.'
            Write-Host "  - If WATCHPOST_VERSION is set in $envFile, it must be a published release, without the `"v`"."
            return
        }

        Write-Info 'Starting watchpost...'
        docker compose up -d
        if ($LASTEXITCODE -ne 0) { Write-Fail 'docker compose up failed.'; return }

        # --- Wait for it to answer ---
        Write-Info 'Waiting for watchpost to start...'
        $up = $false
        foreach ($i in 1..30) {
            try {
                Invoke-WebRequest -Uri "http://localhost:$Port/health" -UseBasicParsing -TimeoutSec 2 | Out-Null
                $up = $true
                break
            } catch {
                Start-Sleep -Seconds 1
            }
        }
        if (-not $up) {
            Write-Fail 'watchpost did not answer on /health within 30 seconds.'
            Write-Host ''
            Write-Host "  Check the log: cd $Dir; docker compose logs"
            return
        }
    } finally {
        Pop-Location
    }

    # --- Done ---
    Write-Host ''
    Write-Info 'watchpost is running.'
    Write-Host ''
    Write-Host "  Open http://localhost:$Port and paste a GitHub token to finish setup."
    Write-Host "  Data is stored in: $(Join-Path $Dir 'data')"
    Write-Host ''
    Write-Host '  Manage it with:'
    Write-Host "    cd $Dir; docker compose logs -f   # Follow the log"
    Write-Host "    cd $Dir; docker compose restart   # Restart"
    Write-Host "    cd $Dir; docker compose up -d     # Apply a change to .env"
    Write-Host "    cd $Dir; docker compose down      # Stop"
    Write-Host ''
    Write-Host '  Update:'
    Write-Host "    cd $Dir; docker compose pull; docker compose up -d"
    Write-Host ''
    Write-Host '  Uninstall:'
    Write-Host "    cd $Dir; docker compose down      # Stop the container"
    Write-Host "    Remove-Item -Recurse -Force $Dir  # Remove the install dir and its data (irreversible)"
    Write-Host ''

    Start-Process "http://localhost:$Port"
}
