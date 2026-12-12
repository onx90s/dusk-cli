# Install Dusk CLI on Windows:
#   irm https://raw.githubusercontent.com/onx90s/dusk-cli/main/install.ps1 | iex
# Settings:
#   PI_VERSION / DUSK_VERSION         (default: latest)
#   PI_INSTALL_DIR / DUSK_INSTALL_DIR (default: %LOCALAPPDATA%\Programs\dusk)
#   DUSK_CODING_AGENT_DIR             (default: %USERPROFILE%\.dusk\agent)
#   PI_RELEASES_URL                   (override release mirror)
#   DUSK_SKIP_ANTIGRAVITY=1           (skip official agy CLI pre-install)
#   DUSK_SKIP_PROFILE_UTF8=1          (skip PowerShell UTF-8 profile block)
# Runs in a script block so `irm | iex` leaves no variables or preferences behind in the session.

& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    $repoUrl = 'https://github.com/onx90s/dusk-cli'

    if ($PSVersionTable.PSEdition -eq 'Core' -and -not $IsWindows) {
        throw 'install.ps1 is for Windows. On Linux and macOS, run: curl -fsSL https://raw.githubusercontent.com/onx90s/dusk-cli/main/install.sh | sh'
    }
    if ($PSVersionTable.PSVersion.Major -lt 6) {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    }

    function Get-DuskFile([string]$Url, [string]$OutFile, [string]$Hint = '') {
        try {
            Invoke-WebRequest -Uri $Url -OutFile $OutFile -UseBasicParsing
        } catch {
            throw "Could not download ${Url}. $($_.Exception.Message)$Hint"
        }
    }

    function Add-UserPathEntry([string]$EntryDir) {
        $normalized = $EntryDir.TrimEnd('\')
        $addedToUser = $false
        # Edit the registry value directly so %VARIABLE% entries in the user Path stay unexpanded.
        $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
        try {
            $userPath = $key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $entries = @($userPath -split ';' | Where-Object { $_ })
            $already = $entries | Where-Object {
                [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') -ieq $normalized
            }
            if (-not $already) {
                $key.SetValue('Path', (($entries + $normalized) -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
                # Changing any user variable this way broadcasts WM_SETTINGCHANGE, so new terminals see the new Path.
                [Environment]::SetEnvironmentVariable('PI_INSTALL_REFRESH', '1', 'User')
                [Environment]::SetEnvironmentVariable('PI_INSTALL_REFRESH', $null, 'User')
                $addedToUser = $true
            }
        } finally {
            $key.Close()
        }
        $inSession = ($env:Path -split ';') | Where-Object { $_.TrimEnd('\') -ieq $normalized }
        if (-not $inSession) {
            $env:Path = if ($env:Path) { "$env:Path;$normalized" } else { $normalized }
        }
        return $addedToUser
    }

    # The machine value names the real CPU, also when this PowerShell runs under x64 emulation on arm64.
    $arch = [Environment]::GetEnvironmentVariable('PROCESSOR_ARCHITECTURE', 'Machine')
    if (-not $arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
    switch ($arch) {
        'AMD64' {
            $target = 'x86_64-pc-windows-msvc'
            $agyPlatform = 'windows_amd64'
        }
        'ARM64' {
            $target = 'aarch64-pc-windows-msvc'
            $agyPlatform = 'windows_arm64'
        }
        default { throw "No dusk release for Windows on $arch. Releases cover x64 and arm64." }
    }

    $base = if ($env:PI_RELEASES_URL) { $env:PI_RELEASES_URL.TrimEnd('/') } else { "$repoUrl/releases" }
    $rawVersion = if ($env:PI_VERSION) { $env:PI_VERSION } elseif ($env:DUSK_VERSION) { $env:DUSK_VERSION } else { '' }
    $version = if ($rawVersion) { $rawVersion.TrimStart('v') } else { 'latest' }
    $rawInstallDir = if ($env:PI_INSTALL_DIR) { $env:PI_INSTALL_DIR } elseif ($env:DUSK_INSTALL_DIR) { $env:DUSK_INSTALL_DIR } else { '' }
    if ($rawInstallDir) {
        $dir = $rawInstallDir
    } elseif ($env:LOCALAPPDATA) {
        $dir = Join-Path $env:LOCALAPPDATA 'Programs\dusk'
    } else {
        throw 'LOCALAPPDATA is not set; set PI_INSTALL_DIR.'
    }
    try {
        $dir = (New-Item -ItemType Directory -Force -Path $dir).FullName.TrimEnd('\')
    } catch {
        throw "Could not create ${dir}. Set PI_INSTALL_DIR to a directory you can write to."
    }

    $installedTag = ''
    $dest = Join-Path $dir 'dusk.exe'
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ('dusk-install-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        $sumsUrl = if ($version -eq 'latest') { "$base/latest/download/SHA256SUMS" } else { "$base/download/v$version/SHA256SUMS" }
        $sumsFile = Join-Path $tmp 'SHA256SUMS'
        Get-DuskFile $sumsUrl $sumsFile
        $sums = @{}
        foreach ($line in Get-Content -LiteralPath $sumsFile) {
            if ($line -match '^([0-9a-fA-F]{64})\s+\*?(\S+)\s*$') { $sums[$Matches[2]] = $Matches[1].ToLowerInvariant() }
        }
        # The release archive for this machine, as the release workflow names it.
        $archive = $sums.Keys | Where-Object { $_ -like "dusk-v*-$target.zip" } | Select-Object -First 1
        if (-not $archive) { throw "The release has no dusk archive for $target (SHA256SUMS: $sumsUrl)" }
        $tag = $archive.Substring('dusk-'.Length, $archive.Length - 'dusk-'.Length - "-$target.zip".Length)
        if ($version -ne 'latest' -and $tag -ne "v$version") {
            throw "The release has no dusk v$version for $target (SHA256SUMS: $sumsUrl)"
        }

        Write-Host "Downloading dusk $tag for $target"
        $zip = Join-Path $tmp $archive
        Get-DuskFile "$base/download/$tag/$archive" $zip
        $actual = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actual -ne $sums[$archive]) {
            throw "Checksum mismatch for ${archive}: expected $($sums[$archive]), got $actual"
        }
        Expand-Archive -LiteralPath $zip -DestinationPath (Join-Path $tmp 'unpacked') -Force
        $exe = Join-Path $tmp "unpacked\dusk-$tag-$target\dusk.exe"
        if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw "$archive does not contain dusk-$tag-$target\dusk.exe" }

        $staged = Join-Path $dir ".dusk.exe.install-$PID"
        try {
            Copy-Item -LiteralPath $exe -Destination $staged -Force
            # A running dusk.exe cannot be replaced but can be moved; dusk deletes this folder when it starts.
            if (Test-Path -LiteralPath $dest) {
                $quarantine = Join-Path $dir '.dusk-update-quarantine'
                New-Item -ItemType Directory -Force -Path $quarantine | Out-Null
                Move-Item -LiteralPath $dest -Destination (Join-Path $quarantine "$([DateTime]::UtcNow.Ticks)-$PID-dusk.exe")
                try { Remove-Item -LiteralPath $quarantine -Recurse -Force } catch { }
            }
            Move-Item -LiteralPath $staged -Destination $dest
        } catch {
            Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
            throw "Could not install dusk to ${dest}: $($_.Exception.Message)"
        }
        $installedTag = $tag
        Write-Host "Installed dusk $tag to $dest"
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }

    if (Add-UserPathEntry $dir) {
        Write-Host "Added $dir to your user Path. Open a new terminal (or use this session right now) to run dusk."
    }

    $first = Get-Command dusk -CommandType Application, ExternalScript -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($first -and $first.Source -ine $dest) {
        Write-Warning "Another dusk comes first on Path: $($first.Source). Remove it, or move $dir before it in your Path."
    }

    # Initialize the Dusk user profile directory (%USERPROFILE%\.dusk\agent by default) without overwriting existing files.
    $userHome = if ($env:USERPROFILE) { $env:USERPROFILE } else { [Environment]::GetFolderPath('UserProfile') }
    $profileDir = $null
    if ($env:DUSK_CODING_AGENT_DIR) {
        $profileDir = $env:DUSK_CODING_AGENT_DIR
    } elseif ($env:PI_CODING_AGENT_DIR) {
        $profileDir = $env:PI_CODING_AGENT_DIR
    } elseif ($userHome) {
        $profileDir = Join-Path $userHome '.dusk\agent'
    }
    if ($profileDir) {
        try {
            foreach ($sub in @('', 'sessions', 'skills', 'prompts', 'themes', 'bin')) {
                $targetDir = if ($sub) { Join-Path $profileDir $sub } else { $profileDir }
                New-Item -ItemType Directory -Force -Path $targetDir | Out-Null
            }
            $settingsPath = Join-Path $profileDir 'settings.json'
            if (-not (Test-Path -LiteralPath $settingsPath)) {
                [IO.File]::WriteAllText($settingsPath, "{}`n", [Text.UTF8Encoding]::new($false))
            }
        } catch {
            Write-Warning "Could not initialize Dusk profile directory at ${profileDir}: $($_.Exception.Message)"
        }
    }

    # Configure UTF-8 console encoding for PowerShell sessions and pre-install official Antigravity CLI (agy.exe)
    # on real installations (skipped when PI_RELEASES_URL is set for offline installer tests).
    $agyBin = $null
    if (-not $env:PI_RELEASES_URL) {
        if ($env:DUSK_SKIP_PROFILE_UTF8 -ne '1') {
            try {
                $utf8NoBom = [Text.UTF8Encoding]::new($false)
                [Console]::InputEncoding = $utf8NoBom
                [Console]::OutputEncoding = $utf8NoBom
                $OutputEncoding = $utf8NoBom
            } catch { }
            try {
                $psProfile = if ($PROFILE -and $PROFILE.CurrentUserCurrentHost) {
                    $PROFILE.CurrentUserCurrentHost
                } elseif ($PROFILE) {
                    [string]$PROFILE
                } else {
                    $null
                }
                if ($psProfile) {
                    $psProfileDir = Split-Path -Parent $psProfile
                    if ($psProfileDir) {
                        New-Item -ItemType Directory -Force -Path $psProfileDir | Out-Null
                    }
                    $existing = if (Test-Path -LiteralPath $psProfile) { Get-Content -Raw -LiteralPath $psProfile } else { '' }
                    if ($null -eq $existing) { $existing = '' }
                    $marker = '# >>> dusk-cli >>>'
                    if ($existing -notlike "*$marker*") {
                        $block = @(
                            '',
                            '# >>> dusk-cli >>>',
                            'try {',
                            '    $__duskUtf8 = [System.Text.UTF8Encoding]::new($false)',
                            '    [Console]::InputEncoding = $__duskUtf8',
                            '    [Console]::OutputEncoding = $__duskUtf8',
                            '    $OutputEncoding = $__duskUtf8',
                            '} catch { }',
                            '# <<< dusk-cli <<<',
                            ''
                        ) -join "`r`n"
                        [IO.File]::AppendAllText($psProfile, $block, [Text.UTF8Encoding]::new($false))
                        Write-Host "Configured UTF-8 console encoding in PowerShell profile: $psProfile"
                    }
                }
            } catch { }
        }

        if ($env:DUSK_SKIP_ANTIGRAVITY -ne '1') {
            $localAppData = if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } elseif ($userHome) { Join-Path $userHome 'AppData\Local' } else { $null }
            if ($localAppData) {
                $agyDir = Join-Path $localAppData 'agy\bin'
                $agyExe = Join-Path $agyDir 'agy.exe'
                $manifestUrl = "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/$agyPlatform.json"
                $agyTmp = Join-Path ([IO.Path]::GetTempPath()) ('dusk-agy-' + [Guid]::NewGuid().ToString('N'))
                try {
                    New-Item -ItemType Directory -Force -Path $agyDir | Out-Null
                    New-Item -ItemType Directory -Force -Path $agyTmp | Out-Null
                    $manifestPath = Join-Path $agyTmp 'manifest.json'
                    Get-DuskFile $manifestUrl $manifestPath ' You can retry later with /login google-antigravity.'
                    $manifest = Get-Content -Raw -LiteralPath $manifestPath | ConvertFrom-Json
                    if (-not $manifest.url -or -not $manifest.sha512) {
                        throw 'Antigravity CLI manifest is missing url or sha512.'
                    }
                    $expectedSha512 = ([string]$manifest.sha512).Trim().ToLowerInvariant()
                    $agyReady = (Test-Path -LiteralPath $agyExe -PathType Leaf) -and
                        ((Get-FileHash -LiteralPath $agyExe -Algorithm SHA512).Hash.ToLowerInvariant() -eq $expectedSha512)
                    if (-not $agyReady) {
                        Write-Host "Downloading official Antigravity CLI (agy v$($manifest.version)) to $agyExe"
                        $stagedAgy = Join-Path $agyDir ".agy.exe.install-$PID"
                        try {
                            Get-DuskFile ([string]$manifest.url) $stagedAgy ' You can retry later with /login google-antigravity.'
                            $actualSha512 = (Get-FileHash -LiteralPath $stagedAgy -Algorithm SHA512).Hash.ToLowerInvariant()
                            if ($actualSha512 -ne $expectedSha512) {
                                throw "Checksum mismatch for agy.exe: expected $expectedSha512, got $actualSha512"
                            }
                            if (Test-Path -LiteralPath $agyExe) {
                                $backupAgy = Join-Path $agyDir ".agy.exe.old-$PID"
                                Remove-Item -LiteralPath $backupAgy -Force -ErrorAction SilentlyContinue
                                Move-Item -LiteralPath $agyExe -Destination $backupAgy
                                try {
                                    Move-Item -LiteralPath $stagedAgy -Destination $agyExe
                                    Remove-Item -LiteralPath $backupAgy -Force -ErrorAction SilentlyContinue
                                } catch {
                                    Move-Item -LiteralPath $backupAgy -Destination $agyExe -ErrorAction SilentlyContinue
                                    throw
                                }
                            } else {
                                Move-Item -LiteralPath $stagedAgy -Destination $agyExe
                            }
                            Write-Host "Installed Antigravity CLI v$($manifest.version) to $agyExe"
                        } catch {
                            Remove-Item -LiteralPath $stagedAgy -Force -ErrorAction SilentlyContinue
                            throw
                        }
                    }
                    [void](Add-UserPathEntry $agyDir)
                    $agyBin = $agyExe
                } catch {
                    Write-Warning "Could not pre-install Antigravity CLI (agy): $($_.Exception.Message)"
                    Write-Warning 'Dusk is installed; run /login google-antigravity inside Dusk to install it later.'
                } finally {
                    Remove-Item -LiteralPath $agyTmp -Recurse -Force -ErrorAction SilentlyContinue
                }
            }
        }
    }

    Write-Host ''
    Write-Host "Dusk CLI $installedTag ready."
    Write-Host "  Binary : $dest"
    if ($profileDir) {
        Write-Host "  Profile: $profileDir"
    }
    if ($agyBin) {
        Write-Host "  Agy CLI: $agyBin"
    }
    Write-Host '  Run    : dusk'
    Write-Host 'Update later with: dusk update --self'
}
