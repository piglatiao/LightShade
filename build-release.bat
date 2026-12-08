@echo off
setlocal
cd /d "%~dp0"
if errorlevel 1 exit /b 1
set "release_output=LightShade.exe"
if not "%~1"=="" set "release_output=%~1"
cargo build --release
if errorlevel 1 exit /b 1
python -B tools\embed_exe_icon.py target\release\lightshade.exe "%release_output%"
if errorlevel 1 exit /b 1
python -B tools\embed_exe_icon.py --verify "%release_output%" "%release_output%"
if errorlevel 1 exit /b 1
python -B tools\verify_release.py "%release_output%"
if errorlevel 1 exit /b 1
echo Built "%release_output%" with its Windows application icon.
