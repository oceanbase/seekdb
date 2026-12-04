$archive = Get-Item dist/seekdb-binary-*.zip
$destination = Join-Path $env:RUNNER_TEMP 'seekdb-package-check'
Expand-Archive -LiteralPath $archive.FullName -DestinationPath $destination
$redist = Get-ChildItem $destination -Recurse -Include msvcp*.dll, vcruntime*.dll, concrt*.dll, ucrtbase.dll
if ($redist) {
  Write-Error "static-CRT package must not ship VC/UCRT runtime DLLs: $($redist.Name -join ', ')"
  exit 1
}
$executable = Get-ChildItem $destination -Filter seekdb.exe -Recurse
& $executable.FullName --version
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
