#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Archive,
    [switch] $RequireSignature,
    [switch] $Desktop,
    [switch] $Performance,
    [switch] $Rendering,
    [switch] $RenderingPerformance,
    [string] $RenderingTlsAddress,
    [string] $BrowserExecutable,
    [string] $PreviousArchive
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$Archive = (Resolve-Path -LiteralPath $Archive).Path
$expected = ((Get-Content -LiteralPath "$Archive.sha256" -Raw).Trim() -split '\s+')[0]
$actual = (Get-FileHash -LiteralPath $Archive).Hash
if ($expected -ne $actual) { throw 'The archive checksum does not match.' }
$stage = [IO.Directory]::CreateTempSubdirectory('anychat-verification-')
try {
    $bundle = Join-Path $stage.FullName 'package'
    Expand-Archive -LiteralPath $Archive -DestinationPath $bundle
    $manifest = Get-Content -LiteralPath (Join-Path $bundle 'build-info.json') -Raw | ConvertFrom-Json
    if ($manifest.target -ne 'x86_64-pc-windows-msvc') { throw 'Expected a Windows x64 package.' }
    if ($RequireSignature -and -not $manifest.signed) { throw 'Expected a signed package.' }
    if (($manifest.files.name | Sort-Object) -join ',' -ne 'anychat-launcher.exe,anychat.exe') {
        throw 'Expected both portable executables.'
    }
    foreach ($binary in $manifest.files) {
        $file = Join-Path $bundle $binary.name
        if ((Get-FileHash -LiteralPath $file).Hash -ne $binary.sha256) { throw "Checksum mismatch for $($binary.name)." }
        if ($manifest.signed) {
            $signature = Get-AuthenticodeSignature -FilePath $file
            if ($signature.Status -ne 'Valid' -or -not $signature.TimeStamperCertificate -or
                $signature.SignerCertificate.Thumbprint -ne $binary.signerThumbprint) {
                throw "Invalid timestamped signature on $($binary.name)."
            }
        }
    }
    $data = Join-Path $stage.FullName 'workspace-data'
    $arguments = @((Join-Path $PSScriptRoot 'smoke-windows-release.mjs'), $bundle, $data)
    if ($Desktop) { $arguments += '--desktop' }
    if ($Performance) { $arguments += '--performance' }
    if ($PreviousArchive) {
        $previous = Join-Path $stage.FullName 'previous-package'
        Expand-Archive -LiteralPath (Resolve-Path -LiteralPath $PreviousArchive).Path -DestinationPath $previous
        $arguments += @('--previous-bundle', $previous)
    }
    $smoke = node @arguments | ConvertFrom-Json
    $report = [ordered]@{
        windows = [Environment]::OSVersion.Version.ToString()
        version = $manifest.version
        commit = $manifest.commit
        dirty = $manifest.dirty
        archiveSha256 = $actual
        signed = $manifest.signed
        smoke = $smoke
    }
    if ($Rendering -or $RenderingPerformance -or $RenderingTlsAddress -or $BrowserExecutable) {
        $renderingArguments = @((Join-Path $PSScriptRoot '../web/tests/rendering/checkRelease.mjs'), $bundle)
        if ($Desktop) { $renderingArguments += '--desktop' }
        if ($RenderingPerformance) { $renderingArguments += '--performance' }
        if ($RenderingTlsAddress) { $renderingArguments += @('--tls-address', $RenderingTlsAddress) }
        if ($BrowserExecutable) { $renderingArguments += @('--browser-exe', $BrowserExecutable) }
        $report.rendering = node @renderingArguments | ConvertFrom-Json
    }
    $report | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath (Join-Path (Split-Path -Parent $Archive) 'verification.json') -Encoding utf8
    Write-Host "Verified $(Split-Path -Leaf $Archive)"
} finally {
    # This directory was allocated solely for the current verification.
    $stage.Delete($true)
}
