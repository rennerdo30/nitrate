# Downloads the pinned LGPL libmpv build for Windows x64, checks its SHA-256
# and unpacks it into -Destination. Prints the path of libmpv-2.dll.
# Nothing is installed; PATH is unchanged. Windows' own tar.exe unpacks 7z.
#
# Build: zhongfly/mpv-winbuild 2026-12-19-af46702b05 (mpv af46702b05), LGPL,
# x86-64-v3 (needs AVX2). It has the D3D11 render API (ADR 0001).
[CmdletBinding()]
param([string]$Destination = 'E:/Development/_cache/tools/libmpv')
$ErrorActionPreference = 'Stop'
$tag = '2026-12-19-af46702b05'
$name = 'mpv-dev-lgpl-x86_64-v3-20261219-git-af46702b05.7z'
$url = "https://github.com/zhongfly/mpv-winbuild/releases/download/$tag/$name"
$expected = '67ADEA8F8A00FC53B8535B9F7E3CC842ED006E389B39C689F80F1BDC2716D4E2'
$dir = Join-Path $Destination $tag
$dll = Join-Path $dir 'extracted/libmpv-2.dll'
if (Test-Path -LiteralPath $dll) { Write-Output $dll; return }
New-Item -ItemType Directory -Force -Path $dir | Out-Null
$archive = Join-Path $dir $name
if (!(Test-Path -LiteralPath $archive)) {
    & "$env:SystemRoot\System32\curl.exe" --fail --silent --show-error --location --retry 4 --retry-all-errors --max-time 600 --output $archive $url
    if ($LASTEXITCODE) { throw "libmpv download failed ($LASTEXITCODE)" }
}
$actual = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash
if ($actual -ne $expected) { Remove-Item -LiteralPath $archive; throw "libmpv checksum mismatch: $actual" }
$out = Join-Path $dir 'extracted'
New-Item -ItemType Directory -Force -Path $out | Out-Null
& "$env:SystemRoot\System32\tar.exe" -xf $archive -C $out
if ($LASTEXITCODE -or !(Test-Path -LiteralPath $dll)) { throw 'libmpv-2.dll missing after unpacking' }
Write-Output $dll
