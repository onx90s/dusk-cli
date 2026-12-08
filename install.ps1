# Install Dusk CLI on Windows: irm https://raw.githubusercontent.com/onx90s/dusk-cli/main/install.ps1 | iex
# Settings: PI_VERSION (default: latest), PI_INSTALL_DIR (default: %LOCALAPPDATA%\Programs\dusk), PI_RELEASES_URL, DUSK_SKIP_ANTIGRAVITY=1.
# Runs in a script block so `irm | iex` leaves no variables or preferences behind in the session.

& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    $repoUrl = 'https://github.com/onx90s/dusk-cli'

    function Get-DuskFile([string]$Url, [string]$OutFile, [string]$Hint) {
        try {
            Invoke-WebRequest -Uri $Url -OutFile $OutFile -UseBasicParsing
        } catch {
            throw "Could not download $Url.$Hint $($_.Exception.Message)"
        }
    }

    if ($PSVersionTable.PSEdition -eq 'Core' -and -not $IsWindows) {
        throw 'install.ps1 is for Windows. On Linux and macOS, run: curl -fsSL https://raw.githubusercontent.com/onx90s/dusk-cli/main/install.sh | sh'
    }
    if ($PSVersionTable.PSVersion.Major -lt 6) {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    }

    # The machine value names the real CPU, also when this PowerShell runs under x64 emulation on arm64.
    $arch = [Environment]::GetEnvironmentVariable('PROCESSOR_ARCHITECTURE', 'Machine')
    if (-not $arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
    switch ($arch) {
        'AMD64' { $target = 'x86_64-pc-windows-msvc' }
        'ARM64' { $target = 'aarch64-pc-windows-msvc' }
        default { throw "No dusk release for Windows on $arch. Releases cover x64 and arm64." }
    }

    $base = if ($env:PI_RELEASES_URL) { $env:PI_RELEASES_URL.TrimEnd('/') } else { "$repoUrl/releases" }
    $version = if ($env:PI_VERSION) { $env:PI_VERSION } else { 'latest' }
    if ($env:PI_INSTALL_DIR) {
        $dir = $env:PI_INSTALL_DIR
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

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ('dusk-install-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        if ($version -eq 'latest') {
            $sumsUrl = "$base/latest/download/SHA256SUMS"
            $wanted = $null
        } else {
            $sumsUrl = "$base/download/v$($version.TrimStart('v'))/SHA256SUMS"
            $wanted = "dusk-v$($version.TrimStart('v'))-$target.zip"
        }
        $sumsFile = Join-Path $tmp 'SHA256SUMS'
        Get-DuskFile $sumsUrl $sumsFile " Check PI_VERSION and the releases at $repoUrl/releases."
        $sums = @{}
        foreach ($line in Get-Content -LiteralPath $sumsFile) {
            if ($line -match '^([0-9a-fA-F]{64})\s+\*?(\S+)\s*$') { $sums[$Matches[2]] = $Matches[1].ToLowerInvariant() }
        }
        $archive = if ($wanted) { $wanted } else { $sums.Keys | Where-Object { $_ -like "dusk-v*-$target.zip" } | Select-Object -First 1 }
        if (-not $archive -or -not $sums.ContainsKey($archive)) {
            throw "The release has no dusk archive for $target (SHA256SUMS: $sumsUrl)"
        }
        $prefixLength = 'dusk-'.Length
        $tag = $archive.Substring($prefixLength, $archive.Length - $prefixLength - "-$target.zip".Length)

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

        $dest = Join-Path $dir 'dusk.exe'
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
        Write-Host "Installed dusk $tag to $dest"
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }

    # Edit the registry value directly so %VARIABLE% entries in the user Path stay unexpanded.
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    try {
        $userPath = $key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $entries = @($userPath -split ';' | Where-Object { $_ })
        $listed = $entries | Where-Object { [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') -eq $dir }
        if (-not $listed) {
            $key.SetValue('Path', (($entries + $dir) -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
            # Changing any user variable this way broadcasts WM_SETTINGCHANGE, so new terminals see the new Path.
            [Environment]::SetEnvironmentVariable('PI_INSTALL_REFRESH', '1', 'User')
            [Environment]::SetEnvironmentVariable('PI_INSTALL_REFRESH', $null, 'User')
            Write-Host "Added $dir to your user Path. Open a new terminal to use dusk."
        }
    } finally {
        $key.Close()
    }
    if (-not (($env:Path -split ';' | ForEach-Object { $_.TrimEnd('\') }) -contains $dir)) { $env:Path = "$env:Path;$dir" }

    $first = Get-Command dusk -CommandType Application, ExternalScript -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($first -and $first.Source -ne $dest) {
        Write-Warning "Another dusk comes first on Path: $($first.Source). Remove it, or move $dir before it in your Path."
    }

    $userHome = if ($env:USERPROFILE) { $env:USERPROFILE } else { [Environment]::GetFolderPath('UserProfile') }
    if ($userHome) {
        try {
            New-Item -ItemType Directory -Force -Path (Join-Path $userHome '.dusk\agent') | Out-Null
        } catch { }
    }

    if (-not $env:PI_RELEASES_URL -and $env:DUSK_SKIP_ANTIGRAVITY -ne '1' -and $userHome) {
        $agySpec = switch ($arch) {
            'AMD64' {
                @{
                    Url = 'https://dl.google.com/agy-extensions/releases/windows/agy-acp-server-1.4.3-windows-x86_64.zip'
                    Sha256 = '54c2e16378d9a4952e1da70e355f3c33c4f284308d6de48ab3e6e34a127bd325'
                    BinaryBytes = 87022872
                    HarnessBytes = 147843736
                }
            }
            'ARM64' {
                @{
                    Url = 'https://dl.google.com/agy-extensions/releases/windows/agy-acp-server-1.4.3-windows-arm64.zip'
                    Sha256 = 'fcd46431ad33d3b510ce0b98fe7b43d095bd8b3f1c363ee2d57faa7ee981c7bb'
                    BinaryBytes = 94238816
                    HarnessBytes = 139322008
                }
            }
        }
        $agyRoot = Join-Path $userHome '.local\opt\agy-acp'
        $agyCurrent = Join-Path $agyRoot 'current'
        $agyBin = Join-Path $agyCurrent 'agy_acp_server.exe'
        $agyHarness = Join-Path $agyCurrent 'localharness_external.exe'
        $agyReady = (Test-Path -LiteralPath $agyBin -PathType Leaf) -and
            (Test-Path -LiteralPath $agyHarness -PathType Leaf) -and
            ((Get-Item -LiteralPath $agyBin).Length -eq $agySpec.BinaryBytes) -and
            ((Get-Item -LiteralPath $agyHarness).Length -eq $agySpec.HarnessBytes)

        if (-not $agyReady) {
            Write-Host "Downloading Antigravity ACP server 1.4.3 into $agyCurrent"
            $agyVersions = Join-Path $agyRoot 'versions'
            $agyStaging = Join-Path $agyVersions ("staging-$PID-" + [Guid]::NewGuid().ToString('N'))
            $agyZip = Join-Path $agyVersions "agy-acp-1.4.3-$PID.zip"
            try {
                New-Item -ItemType Directory -Force -Path $agyVersions | Out-Null
                Get-DuskFile $agySpec.Url $agyZip ' You can retry later with /login google-antigravity.'
                $agyActual = (Get-FileHash -LiteralPath $agyZip -Algorithm SHA256).Hash.ToLowerInvariant()
                if ($agyActual -ne $agySpec.Sha256) {
                    throw "Checksum mismatch for Antigravity ACP server: expected $($agySpec.Sha256), got $agyActual"
                }
                New-Item -ItemType Directory -Force -Path $agyStaging | Out-Null
                Expand-Archive -LiteralPath $agyZip -DestinationPath $agyStaging -Force
                $stagedBin = Join-Path $agyStaging 'agy_acp_server.exe'
                $stagedHarness = Join-Path $agyStaging 'localharness_external.exe'
                if (-not (Test-Path -LiteralPath $stagedBin -PathType Leaf) -or
                    -not (Test-Path -LiteralPath $stagedHarness -PathType Leaf) -or
                    (Get-Item -LiteralPath $stagedBin).Length -ne $agySpec.BinaryBytes -or
                    (Get-Item -LiteralPath $stagedHarness).Length -ne $agySpec.HarnessBytes) {
                    throw 'Antigravity ACP archive holds unexpected files.'
                }
                if (Test-Path -LiteralPath $agyCurrent) {
                    Remove-Item -LiteralPath $agyCurrent -Recurse -Force
                }
                Move-Item -LiteralPath $agyStaging -Destination $agyCurrent
                Write-Host "Installed Antigravity ACP server 1.4.3 to $agyBin"
            } catch {
                Write-Warning "Could not pre-install Antigravity ACP server: $($_.Exception.Message)"
                Write-Warning 'Dusk is installed; run /login google-antigravity inside Dusk to install it later.'
            } finally {
                Remove-Item -LiteralPath $agyZip -Force -ErrorAction SilentlyContinue
                Remove-Item -LiteralPath $agyStaging -Recurse -Force -ErrorAction SilentlyContinue
            }
        }
    }
    Write-Host 'Update later with: dusk update --self'
}
