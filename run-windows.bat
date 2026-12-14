@echo off
setlocal EnableExtensions
cd /d "%~dp0"

rem Cleanroom is a standalone program: cleanroom.exe, next to this file.
set "EXE=%~dp0cleanroom.exe"
if exist "%EXE%" goto :run

set "EXE=%~dp0target\release\cleanroom.exe"
if exist "%EXE%" goto :run

rem From the sources: built once with Rust (cargo).
where cargo >nul 2>&1
if errorlevel 1 goto :no_rust
echo Preparing Cleanroom: building, a few minutes the first time...
cargo build --release || goto :error
if not exist "%EXE%" goto :error

:run
start "Cleanroom" "%EXE%" %*
exit /b 0

:no_rust
echo.
echo cleanroom.exe cannot be found and Rust is not installed.
echo Use the archive that contains the prebuilt program,
echo or install Rust from https://rustup.rs and run this file again.
pause
exit /b 1

:error
echo.
echo Building Cleanroom failed.
pause
exit /b 1
