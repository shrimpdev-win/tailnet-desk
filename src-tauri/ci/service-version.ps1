# Link the same version into the service as the main executable.
$ErrorActionPreference = 'Stop'
$version = (Get-Content -Raw -Encoding UTF8 package.json | ConvertFrom-Json).version
if ($version -notmatch '^\d+\.\d+\.\d+$') { throw 'A numeric release version is required' }
$tuple = $version.Replace('.',',') + ',0'
$rc = Get-ChildItem -Path "$([Environment]::GetFolderPath('ProgramFilesX86'))\Windows Kits\10\bin\*\x64\rc.exe" |
    Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1
if (!$rc) { throw 'Windows SDK not found' }
$path = Join-Path $PWD 'target\release\service-version'
@"
1 VERSIONINFO
 FILEVERSION $tuple
 PRODUCTVERSION $tuple
 FILEOS 0x40004
 FILETYPE 0x1
 BEGIN
  BLOCK "StringFileInfo"
  BEGIN
   BLOCK "040904B0"
   BEGIN
    VALUE "CompanyName", "shrimpdev-win\0"
    VALUE "FileDescription", "TailnetDesk Remote Desktop Service\0"
    VALUE "FileVersion", "$version\0"
    VALUE "OriginalFilename", "tailnet-desk-svc.exe\0"
    VALUE "ProductName", "TailnetDesk\0"
    VALUE "ProductVersion", "$version\0"
   END
  END
  BLOCK "VarFileInfo"
  BEGIN
   VALUE "Translation", 0x409, 1200
  END
 END
"@ | Set-Content -Encoding Ascii -LiteralPath "$path.rc"
& $rc.FullName /nologo /fo "$path.res" "$path.rc"
if ($LASTEXITCODE) { throw 'Service version resource failed' }
cargo rustc --release --locked -p tailnet-desk-service --bin tailnet-desk-svc -- -C "link-arg=$path.res"
if ($LASTEXITCODE) { throw 'Service resource link failed' }
foreach ($binary in 'tailnet-desk.exe','tailnet-desk-svc.exe') {
    $product = (Get-Item "target/release/$binary").VersionInfo.ProductVersion
    if ($product -notin $version,"$version.0") { throw "$binary product version mismatch" }
}
