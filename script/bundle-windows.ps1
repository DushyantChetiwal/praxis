[CmdletBinding(DefaultParameterSetName = 'Combined')]
Param(
    [Parameter(ParameterSetName = 'Combined')]
    [Parameter(ParameterSetName = 'DesktopOnly')][Alias('i')][switch]$Install,
    [Parameter(ParameterSetName = 'DesktopOnly')][switch]$DesktopOnly,
    [Parameter(ParameterSetName = 'RemoteServerOnly')][switch]$RemoteServerOnly,
    [Parameter()][Alias('h')][switch]$Help,
    [Parameter()][Alias('a')][string]$Architecture,
    [Parameter()][string]$Name
)

. "$PSScriptRoot/lib/workspace.ps1"

# https://stackoverflow.com/questions/57949031/powershell-script-stops-if-program-fails-like-bash-set-o-errexit
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$buildSuccess = $false
$canCodeSign = $false
$buildDesktop = -not $RemoteServerOnly
$buildRemoteServer = -not $DesktopOnly

if ($Help) {
    Write-Output "Usage: bundle-windows.ps1 [-DesktopOnly | -RemoteServerOnly] [-Architecture x86_64|aarch64] [-Install]"
    Write-Output "Build the Windows desktop installer and standalone remote server by default."
    Write-Output "Options:"
    Write-Output "  -DesktopOnly      Build only the desktop installer, including the staged Linux server for WSL."
    Write-Output "  -RemoteServerOnly Build only the standalone Windows remote server ZIP."
    Write-Output "  -Architecture, -a Which architecture to build (x86_64 or aarch64)."
    Write-Output "  -Install, -i      Run the installer after building (not valid with -RemoteServerOnly)."
    Write-Output "  -Help, -h         Show this help message."
    exit 0
}

$OSArchitecture = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
    "X64" { "x86_64" }
    "Arm64" { "aarch64" }
    default { throw "Unsupported architecture" }
}

$Architecture = if ($Architecture) {
    $Architecture
} else {
    $OSArchitecture
}

# Both bundle modes use the same release profile unless explicitly overridden.
$CargoProfile = if ($env:PRAXIS_CARGO_PROFILE) { $env:PRAXIS_CARGO_PROFILE } else { "release" }
$CargoOutDir = "./target/$Architecture-pc-windows-msvc/$CargoProfile"

function Get-VSArch {
    param(
        [string]$Arch
    )

    switch ($Arch) {
        "x86_64" { "amd64" }
        "aarch64" { "arm64" }
    }
}

# Which edition of Visual Studio is installed is not knowable in advance: CI
# images ship Enterprise, most desktops have Community, and either may be
# Professional. `vswhere` is installed alongside every Visual Studio since 2017
# and is the supported way to ask, so this works wherever the C++ toolset is.
function Get-VsDevShell {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path $vswhere) {
        $installPath = & $vswhere -latest -products * `
            -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 `
            -property installationPath
        if ($installPath) {
            $devShell = Join-Path $installPath 'Common7\Tools\Launch-VsDevShell.ps1'
            if (Test-Path $devShell) {
                return $devShell
            }
        }
    }
    throw "Could not find Launch-VsDevShell.ps1. Install Visual Studio with the " + `
        "'Desktop development with C++' workload."
}

Push-Location
& (Get-VsDevShell) -Arch (Get-VSArch -Arch $Architecture) -HostArch (Get-VSArch -Arch $OSArchitecture)
Pop-Location

$target = "$Architecture-pc-windows-msvc"

function InitializeBundleEnvironment {
    $workspace = $env:ZED_WORKSPACE
    $version = $env:RELEASE_VERSION
    if ([string]::IsNullOrWhiteSpace($workspace) -or [string]::IsNullOrWhiteSpace($version)) {
        # The shared helper sets both values; retain any workflow-supplied override.
        ParseZedWorkspace
        if (-not [string]::IsNullOrWhiteSpace($workspace)) {
            $env:ZED_WORKSPACE = $workspace
        }
        if (-not [string]::IsNullOrWhiteSpace($version)) {
            $env:RELEASE_VERSION = $version
        }
    }

    if ([string]::IsNullOrWhiteSpace($env:ZED_RELEASE_CHANNEL)) {
        $env:ZED_RELEASE_CHANNEL = if (-not [string]::IsNullOrWhiteSpace($env:RELEASE_CHANNEL)) {
            $env:RELEASE_CHANNEL
        } else {
            Get-Content "$env:ZED_WORKSPACE\crates\zed\RELEASE_CHANNEL"
        }
    }
    $env:RELEASE_CHANNEL = $env:ZED_RELEASE_CHANNEL
}

InitializeBundleEnvironment
$channel = $env:ZED_RELEASE_CHANNEL

$appExeName = "Zed"
$appSetupName = "Zed-$Architecture"
$appPublisher = "Zed Industries"
$appPublisherUrl = "https://www.zed.dev/"
$appSupportUrl = "https://www.zed.dev/"
$appUpdatesUrl = "https://www.zed.dev/"
$licenseFile = "script\terms\terms.rtf"
switch ($channel) {
    "stable" {
        $appId = "{{2DB0DA96-CA55-49BB-AF4F-64AF36A86712}"
        $appIconName = "app-icon"
        $appName = "Zed"
        $appMutex = "Zed-Stable-Instance-Mutex"
        $regValueName = "Zed"
        $appUserId = "ZedIndustries.Zed"
        $appShellNameShort = "&Zed"
        $explorerCommandClsid = "6a1f6b13-3b82-48a1-9e06-7bb0a6d0bffd"
    }
    "preview" {
        $appId = "{{F70E4811-D0E2-4D88-AC99-D63752799F95}"
        $appIconName = "app-icon-preview"
        $appName = "Zed Preview"
        $appMutex = "Zed-Preview-Instance-Mutex"
        $regValueName = "ZedPreview"
        $appUserId = "ZedIndustries.Zed.Preview"
        $appShellNameShort = "&Zed Preview"
        $explorerCommandClsid = "af8e85ea-fb20-4db2-93cf-56513c1ec697"
    }
    "nightly" {
        $appId = "{{1BDB21D3-14E7-433C-843C-9C97382B2FE0}"
        $appIconName = "app-icon-nightly"
        $appName = "Zed Nightly"
        $appMutex = "Zed-Nightly-Instance-Mutex"
        $regValueName = "ZedNightly"
        $appUserId = "ZedIndustries.Zed.Nightly"
        $appShellNameShort = "&Zed Nightly"
        $explorerCommandClsid = "266f2cfe-1653-42af-b55c-fe3590c83871"
    }
    "dev" {
        $appId = "{{F58CF30B-7BF0-454B-97D7-72EC55F0DE36}"
        $appIconName = "app-icon-dev"
        $appName = "Praxis Dev"
        $appSetupName = "Praxis-$Architecture"
        $appExeName = "Praxis"
        # The mutex name here must match release_channel::app_identifier.
        $appMutex = "Praxis-Dev-Instance-Mutex"
        $regValueName = "PraxisDev"
        $appUserId = "DushyantChetiwal.Praxis.Dev"
        $appShellNameShort = "&Praxis Dev"
        $appPublisher = "Praxis Contributors"
        $appPublisherUrl = "https://github.com/DushyantChetiwal/praxis"
        $appSupportUrl = "https://github.com/DushyantChetiwal/praxis/issues"
        $appUpdatesUrl = "https://github.com/DushyantChetiwal/praxis/releases"
        $licenseFile = "script\terms\praxis.rtf"
        $explorerCommandClsid = $null
    }
    default { throw "Can't bundle installer for $channel." }
}

function CheckEnvironmentVariables {
    if(-not $env:CI) {
        return
    }

    $requiredVars = @('ZED_WORKSPACE', 'RELEASE_VERSION', 'ZED_RELEASE_CHANNEL')

    foreach ($var in $requiredVars) {
        if ([string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable($var))) {
            Write-Error "$var is not set"
            exit 1
        }
    }

    # On PRs from forks the signing secrets are not populated,
    # so skip code signing instead of failing, like bundle-mac does.
    $signingVars = @(
        'AZURE_TENANT_ID', 'AZURE_CLIENT_ID', 'AZURE_CLIENT_SECRET',
        'ACCOUNT_NAME', 'CERT_PROFILE_NAME', 'ENDPOINT',
        'FILE_DIGEST', 'TIMESTAMP_DIGEST', 'TIMESTAMP_SERVER'
    )

    $missingVars = @($signingVars | Where-Object { [string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable($_)) })
    if ($missingVars.Count -eq 0) {
        $script:canCodeSign = $true
    } else {
        Write-Host "====== WARNING ======"
        Write-Host "One or more of the following variables are missing: $($missingVars -join ', ')"
        Write-Host "This bundle will not be code signed"
        Write-Host "====== WARNING ======"
    }
}

function PrepareForBundle {
    rustup target add $target
    if (-not $buildDesktop) {
        return
    }

    if (Test-Path "$innoDir") {
        Remove-Item -Path "$innoDir" -Recurse -Force
    }
    New-Item -Path "$innoDir" -ItemType Directory -Force
    Copy-Item -Path "$env:ZED_WORKSPACE\crates\zed\resources\windows\*" -Destination "$innoDir" -Recurse -Force
    New-Item -Path "$innoDir\bin" -ItemType Directory -Force
    New-Item -Path "$innoDir\tools" -ItemType Directory -Force
}

# Staged last rather than first, so a CI run can build the Linux remote server
# at the same time as this installer and hand it over once both are done.
function StageLinuxRemoteServer {
    $linuxRemoteServerName = "zed-remote-server-linux-x86_64.gz"
    $stagedLinuxRemoteServer = Join-Path $env:ZED_WORKSPACE "target\$linuxRemoteServerName"
    $artifact = $env:PRAXIS_LINUX_REMOTE_SERVER_ARTIFACT
    if ($artifact -and -not (Test-Path $stagedLinuxRemoteServer -PathType Leaf)) {
        # Downloads the artifact from the workflow run this build is part of.
        $deadline = (Get-Date).AddMinutes(90)
        while ($true) {
            # Not there yet is expected, so a failed download is retried rather
            # than allowed to stop the script.
            try {
                $PSNativeCommandUseErrorActionPreference = $false
                & gh run download $env:GITHUB_RUN_ID --repo $env:GITHUB_REPOSITORY --name $artifact --dir (Join-Path $env:ZED_WORKSPACE "target")
            }
            catch {
                Write-Output "Download attempt failed: $_"
            }
            finally {
                $PSNativeCommandUseErrorActionPreference = $true
            }
            if (Test-Path $stagedLinuxRemoteServer -PathType Leaf) {
                break
            }
            if ((Get-Date) -gt $deadline) {
                throw "The Linux remote server artifact $artifact did not arrive in time"
            }
            Write-Output "Waiting for the Linux remote server artifact $artifact"
            Start-Sleep -Seconds 60
        }
    }
    if (Test-Path $stagedLinuxRemoteServer -PathType Leaf) {
        Copy-Item $stagedLinuxRemoteServer (Join-Path $innoDir $linuxRemoteServerName) -Force
        Write-Output "Staged bundled Linux remote server"
    }
    else {
        Write-Warning "No staged Linux remote server found at $stagedLinuxRemoteServer; WSL will use the source-build fallback"
    }
}

function GenerateLicenses {
    . $PSScriptRoot/generate-licenses.ps1
}

function BuildZedAndItsFriends {
    Write-Output "Building Zed and its friends, for channel: $channel"
    # Build zed.exe, cli.exe and auto_update_helper.exe
    cargo --config .cargo/bundle-config.toml build --profile $CargoProfile --package zed --package cli --package auto_update_helper --target $target
    Copy-Item -Path ".\$CargoOutDir\zed.exe" -Destination "$innoDir\Zed.exe" -Force
    Copy-Item -Path ".\$CargoOutDir\cli.exe" -Destination "$innoDir\cli.exe" -Force
    Copy-Item -Path ".\$CargoOutDir\auto-update-helper.exe" -Destination "$innoDir\auto_update_helper.exe" -Force
}

function BuildRemoteServer {
    Write-Output "Building remote_server for $target"
    cargo --config .cargo/bundle-config.toml build --profile $CargoProfile --package remote_server --target $target

    # SSH clients expect remote_server.exe inside the archive. Remote-only
    # bundles have no installer staging, so rename it in its own folder.
    $remoteServerStaging = "$env:ZED_WORKSPACE\target\remote-server-staging"
    New-Item -ItemType Directory -Path $remoteServerStaging -Force | Out-Null
    Copy-Item -Path ".\$CargoOutDir\remote-server.exe" -Destination "$remoteServerStaging\remote_server.exe" -Force
    $remoteServerSrc = (Resolve-Path "$remoteServerStaging\remote_server.exe").Path

    if ($canCodeSign) {
        Write-Output "Code signing remote_server.exe"
        & "$env:ZED_WORKSPACE\crates\zed\resources\windows\sign.ps1" $remoteServerSrc
    }

    $remoteServerDst = "$env:ZED_WORKSPACE\target\zed-remote-server-windows-$Architecture.zip"
    Write-Output "Compressing remote_server to $remoteServerDst"
    Compress-Archive -Path $remoteServerSrc -DestinationPath $remoteServerDst -Force
    Remove-Item -Path $remoteServerSrc -Force

    Write-Output "Remote server compressed successfully"
}

function GetBundleDebugSymbols {
    if ($buildDesktop) {
        ".\$CargoOutDir\zed.pdb"
        ".\$CargoOutDir\cli.pdb"
        ".\$CargoOutDir\auto_update_helper.pdb"
        if ($explorerCommandClsid) {
            ".\$CargoOutDir\explorer_command.pdb"
        }
    }
    if ($buildRemoteServer) {
        ".\$CargoOutDir\remote_server.pdb"
    }
}

function ZipZedAndItsFriendsDebug {
    $items = @(GetBundleDebugSymbols)
    Compress-Archive -Path $items -DestinationPath $debugArchive -Force
}


function UploadToSentry {
    if (-not (Get-Command "sentry-cli" -ErrorAction SilentlyContinue)) {
        Write-Output "sentry-cli not found. skipping sentry upload."
        Write-Output "install with: 'winget install -e --id=Sentry.sentry-cli'"
        return
    }
    if ([string]::IsNullOrWhiteSpace($env:SENTRY_AUTH_TOKEN)) {
        Write-Output "missing SENTRY_AUTH_TOKEN. skipping sentry upload."
        return
    }
    Write-Output "Uploading bundle debug symbols to sentry..."
    # Do not scan the target directory: caches may contain binaries from another mode.
    $items = @(GetBundleDebugSymbols)
    for ($i = 1; $i -le 3; $i++) {
        try {
            sentry-cli debug-files upload --include-sources --wait -p zed -o zed-dev @items
            break
        }
        catch {
            Write-Output "Sentry upload attempt $i failed: $_"
            if ($i -eq 3) {
                Write-Output "All sentry upload attempts failed"
                throw
            }
            Start-Sleep -Seconds 2
        }
    }
}

function MakeAppx {
    New-Item -Path "$innoDir\make_appx" -ItemType Directory -Force
    New-Item -Path "$innoDir\appx" -ItemType Directory -Force
    Copy-Item -Path "$env:ZED_WORKSPACE\crates\zed\resources\$appIconName.png" -Destination "$innoDir\appx\Logo.png"

    $values = @{
        PackageName = $appUserId
        ApplicationId = $regValueName
        DisplayName = $appName
        ExplorerCommandClsid = $explorerCommandClsid
    }
    $manifest = Get-Content -Raw -LiteralPath "$innoDir\AppxManifest.xml.in"
    foreach ($key in $values.Keys) {
        $manifest = $manifest.Replace("@$key@", $values[$key])
    }
    Set-Content -LiteralPath "$innoDir\make_appx\AppxManifest.xml" -Value $manifest -Encoding utf8
    $sdk = "C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64"
    & "$sdk\makeappx.exe" pack /d "$innoDir\make_appx" /p "$innoDir\appx\Zed.appx" /nv
}

function SignZedAndItsFriends {
    if (-not $canCodeSign) {
        return
    }

    $files = "$innoDir\Zed.exe,$innoDir\cli.exe,$innoDir\auto_update_helper.exe"
    if ($explorerCommandClsid) {
        $files += ",$innoDir\appx\explorer_command.dll,$innoDir\appx\Zed.appx"
    }
    & "$innoDir\sign.ps1" $files
}

function DownloadConpty {
    $url = "https://github.com/microsoft/terminal/releases/download/v1.25.3131.0/Microsoft.Windows.Console.ConPTY.1.25.261109001.nupkg"
    $zipPath = ".\Microsoft.Windows.Console.ConPTY.1.25.261109001.nupkg"
    Invoke-WebRequest -Uri $url -OutFile $zipPath
    Expand-Archive -Path $zipPath -DestinationPath ".\conpty" -Force
}

function CollectFiles {
    $cliName = if ($channel -eq "dev") { "praxis" } else { "zed" }
    Move-Item -Path "$innoDir\cli.exe" -Destination "$innoDir\bin\$cliName.exe" -Force
    Move-Item -Path "$innoDir\zed.sh" -Destination "$innoDir\bin\$cliName" -Force
    Move-Item -Path "$innoDir\auto_update_helper.exe" -Destination "$innoDir\tools\auto_update_helper.exe" -Force
    if($Architecture -eq "aarch64") {
        New-Item -Type Directory -Path "$innoDir\arm64" -Force
        Move-Item -Path ".\conpty\build\native\runtimes\arm64\OpenConsole.exe" -Destination "$innoDir\arm64\OpenConsole.exe" -Force
        Move-Item -Path ".\conpty\runtimes\win-arm64\native\conpty.dll" -Destination "$innoDir\conpty.dll" -Force
    }
    else {
        New-Item -Type Directory -Path "$innoDir\x64" -Force
        New-Item -Type Directory -Path "$innoDir\arm64" -Force
        Move-Item -Path ".\conpty\build\native\runtimes\x64\OpenConsole.exe" -Destination "$innoDir\x64\OpenConsole.exe" -Force
        Move-Item -Path ".\conpty\build\native\runtimes\arm64\OpenConsole.exe" -Destination "$innoDir\arm64\OpenConsole.exe" -Force
        Move-Item -Path ".\conpty\runtimes\win-x64\native\conpty.dll" -Destination "$innoDir\conpty.dll" -Force
    }
}

function BuildInstaller {
    $issFilePath = "$innoDir\zed.iss"

    # Windows runner 2022 default has iscc in PATH, https://github.com/actions/runner-images/blob/main/images/windows/Windows2022-Readme.md
    # Currently, we are using Windows 2022 runner.
    # Windows runner 2025 doesn't have iscc in PATH for now, https://github.com/actions/runner-images/issues/11228
    $innoSetupPath = "C:\Program Files (x86)\Inno Setup 6\ISCC.exe"

    $definitions = @{
        "AppId"          = $appId
        "AppIconName"    = $appIconName
        "OutputDir"      = "$env:ZED_WORKSPACE\target"
        "AppSetupName"   = $appSetupName
        "AppName"        = $appName
        "AppDisplayName" = $appName
        "AppPublisher"   = $appPublisher
        "AppPublisherUrl" = $appPublisherUrl
        "AppSupportUrl"  = $appSupportUrl
        "AppUpdatesUrl"  = $appUpdatesUrl
        "LicenseFile"    = $licenseFile
        "RegValueName"   = $regValueName
        "AppMutex"       = $appMutex
        "AppExeName"     = $appExeName
        "ResourcesDir"   = "$innoDir"
        "ShellNameShort" = $appShellNameShort
        "AppUserId"      = $appUserId
        "Version"        = "$env:RELEASE_VERSION"
        "SourceDir"      = "$env:ZED_WORKSPACE"
    }

    $defs = @()
    if ($explorerCommandClsid) {
        $defs += "/dWithExplorerExtension"
    }
    foreach ($key in $definitions.Keys) {
        $defs += "/d$key=`"$($definitions[$key])`""
    }

    $innoArgs = @($issFilePath) + $defs
    if($canCodeSign) {
        # Checked by zed.iss to decide whether to sign the installer.
        $env:ZED_SIGN_BUNDLE = "1"
        $signTool = "powershell.exe -ExecutionPolicy Bypass -File $innoDir\sign.ps1 `$f"
        $innoArgs += "/sDefaultsign=`"$signTool`""
    }

    # Execute Inno Setup
    Write-Host "🚀 Running Inno Setup: $innoSetupPath $innoArgs"
    $process = Start-Process -FilePath $innoSetupPath -ArgumentList $innoArgs -NoNewWindow -Wait -PassThru

    if ($process.ExitCode -eq 0) {
        Write-Host "✅ Inno Setup successfully compiled the installer"
        Write-Output "SETUP_PATH=target/$appSetupName.exe" >> $env:GITHUB_ENV
        $script:buildSuccess = $true
    }
    else {
        Write-Host "❌ Inno Setup failed: $($process.ExitCode)"
        $script:buildSuccess = $false
    }
}

function InvokeBundlePipeline {
    CheckEnvironmentVariables
    PrepareForBundle
    if ($buildDesktop) {
        GenerateLicenses
        BuildZedAndItsFriends
    }
    if ($buildRemoteServer) {
        BuildRemoteServer
    }
    if ($buildDesktop) {
        if ($explorerCommandClsid) {
            cargo --config .cargo/bundle-config.toml build --profile $CargoProfile --features $channel --no-default-features --package explorer_command --target $target
            MakeAppx
            Copy-Item -Path ".\$CargoOutDir\explorer_command.dll" -Destination "$innoDir\appx\explorer_command.dll" -Force
        }
        SignZedAndItsFriends
    }
    ZipZedAndItsFriendsDebug
    if ($buildDesktop) {
        DownloadAMDGpuServices
        DownloadConpty
        CollectFiles
        StageLinuxRemoteServer
        BuildInstaller
    } else {
        $script:buildSuccess = $true
    }

    if ($env:CI) {
        UploadToSentry
    }
}

$innoDir = "$env:ZED_WORKSPACE\inno\$Architecture"
$debugName = if ($buildDesktop) { "zed" } else { "zed-remote-server" }
$debugArchive = "$CargoOutDir\$debugName-$env:RELEASE_VERSION-$env:ZED_RELEASE_CHANNEL.dbg.zip"

InvokeBundlePipeline

if ($buildSuccess) {
    Write-Output "Build successful"
    if ($Install) {
        Write-Output "Installing Zed..."
        Start-Process -FilePath "$env:ZED_WORKSPACE/target/ZedEditorUserSetup-x64-$env:RELEASE_VERSION.exe"
    }
    exit 0
}
else {
    Write-Output "Build failed"
    exit 1
}
