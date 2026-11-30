#Requires -Version 7.0
[CmdletBinding()]
param(
    [string] $OutputDirectory = 'target/windows-release',
    [string] $CertificateThumbprint = $env:ANYCHAT_SIGNING_THUMBPRINT,
    [string] $TimestampUrl = 'http://timestamp.digicert.com'
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$repository = Split-Path -Parent $PSScriptRoot
$target = 'x86_64-pc-windows-msvc'
if (-not $IsWindows) { throw 'Build the Windows release on a Windows host.' }

Push-Location -LiteralPath $repository
try {
    $metadata = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
    $desktop = $metadata.packages | Where-Object name -EQ 'anychat-desktop'
    $launcher = $metadata.packages | Where-Object name -EQ 'anychat-launcher'
    $config = Get-Content -LiteralPath 'src-tauri/tauri.conf.json' -Raw | ConvertFrom-Json
    if ($desktop.version -ne $launcher.version -or $desktop.version -ne $config.version) {
        throw 'Desktop, Launcher and Tauri versions must match.'
    }

    pnpm build:web
    $compiler = rustc -vV
    if ($compiler -contains "host: $target" -and -not $env:CARGO_BUILD_TARGET) {
        cargo build --locked --release -p anychat-desktop -p anychat-launcher
        $build = Join-Path $metadata.target_directory 'release'
    } else {
        cargo build --locked --release --target $target -p anychat-desktop -p anychat-launcher
        $build = Join-Path $metadata.target_directory "$target/release"
    }

    $output = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
    [void][IO.Directory]::CreateDirectory($output)
    $stage = [IO.Directory]::CreateTempSubdirectory('anychat-release-')
    try {
        Copy-Item -LiteralPath (Join-Path $build 'anychat-desktop.exe') -Destination (Join-Path $stage.FullName 'anychat.exe')
        Copy-Item -LiteralPath (Join-Path $build 'anychat-launcher.exe') -Destination $stage.FullName
        Copy-Item -LiteralPath 'release/WINDOWS.md' -Destination $stage.FullName
        $binaries = Get-ChildItem -LiteralPath $stage.FullName -Filter '*.exe'
        $signed = -not [string]::IsNullOrWhiteSpace($CertificateThumbprint)
        if ($signed) {
            $signTool = (Get-Command signtool.exe -ErrorAction SilentlyContinue).Source
            if (-not $signTool) {
                $signTool = Get-ChildItem -Path "${env:ProgramFiles(x86)}/Windows Kits/10/bin/*/x64/signtool.exe" |
                    Sort-Object { [version] $_.Directory.Parent.Name } -Descending |
                    Select-Object -First 1 -ExpandProperty FullName
            }
            if (-not $signTool) { throw 'Install Windows SDK SignTool to sign a release.' }
            foreach ($binary in $binaries) {
                & $signTool sign /sha1 $CertificateThumbprint /fd SHA256 /tr $TimestampUrl /td SHA256 $binary.FullName
                & $signTool verify /pa /all /tw $binary.FullName
                $signature = Get-AuthenticodeSignature -FilePath $binary.FullName
                if ($signature.Status -ne 'Valid' -or -not $signature.TimeStamperCertificate) {
                    throw "A valid timestamped signature is required on $($binary.Name)."
                }
            }
        }

        $manifest = [ordered]@{
            version = $desktop.version
            target = $target
            commit = (git rev-parse HEAD)
            dirty = [bool](git status --porcelain)
            signed = $signed
            files = @($binaries | ForEach-Object {
                $signature = Get-AuthenticodeSignature -FilePath $_.FullName
                [ordered]@{
                    name = $_.Name
                    sha256 = (Get-FileHash -LiteralPath $_.FullName).Hash
                    signature = $signature.Status.ToString()
                    signerThumbprint = $signature.SignerCertificate.Thumbprint
                }
            })
        }
        $manifest | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $stage.FullName 'build-info.json') -Encoding utf8
        $variant = if ($signed) { '' } else { '-unsigned' }
        $name = "AnyChat-$($desktop.version)-windows-x64$variant.zip"
        $archive = Join-Path $output $name
        $entries = @(Get-ChildItem -LiteralPath $stage.FullName | Select-Object -ExpandProperty FullName)
        Compress-Archive -LiteralPath $entries -DestinationPath $archive -Force
        "$((Get-FileHash -LiteralPath $archive).Hash.ToLowerInvariant())  $name" |
            Set-Content -LiteralPath "$archive.sha256" -Encoding utf8
        Write-Output $archive
    } finally {
        # This directory was allocated solely for the current package.
        $stage.Delete($true)
    }
} finally {
    Pop-Location
}
