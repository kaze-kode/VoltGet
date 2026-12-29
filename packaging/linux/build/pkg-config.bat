@echo off
rem Stands in for pkg-config in a cross-build on Windows: it knows fontconfig alone, from %VG_SYSROOT%\lib.
setlocal
set lib=
set mode=libs
for %%a in (%*) do (
  if "%%a"=="--modversion" set mode=ver
  set lib=%%a
)
if not "%lib%"=="fontconfig" (
  echo Package %lib% was not found 1>&2
  exit /b 1
)
if "%mode%"=="ver" (echo 2.13.1) else (echo -L%VG_SYSROOT%/lib -lfontconfig)
