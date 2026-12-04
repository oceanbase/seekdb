$tools = Join-Path $env:RUNNER_TEMP 'wix'
dotnet tool install wix --version 4.0.6 --tool-path $tools
if ($LASTEXITCODE) { exit $LASTEXITCODE }
$env:PATH = "$tools;$env:PATH"
wix extension add WixToolset.UI.wixext/4.0.6
if ($LASTEXITCODE) { exit $LASTEXITCODE }
$configurator = Join-Path $env:RUNNER_TEMP 'configurator'
dotnet publish tools/windows/seekdbConfigurator -c Release -r win-x64 --self-contained true `
    -p:PublishSingleFile=true -p:IncludeNativeLibrariesForSelfExtract=true -o $configurator
if ($LASTEXITCODE) { exit $LASTEXITCODE }
python package/msi/build_msi.py --configurator "$configurator/seekdbConfigurator.exe" `
    --version $env:PACKAGE_VERSION --release $env:GITHUB_RUN_NUMBER --output dist/packages
if ($LASTEXITCODE) { exit $LASTEXITCODE }
$msi = Get-Item dist/packages/*.msi
$install = Start-Process msiexec -ArgumentList "/i `"$($msi.FullName)`" /qn /norestart" -Wait -PassThru
if ($install.ExitCode) { exit $install.ExitCode }
Get-Item "$env:ProgramFiles/seekdb/bin/seekdbConfigurator.exe" -ErrorAction Stop
& "$env:ProgramFiles/seekdb/bin/seekdb.exe" --version
