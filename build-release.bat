@echo off
setlocal
cd /d "%~dp0"
if errorlevel 1 exit /b 1
cargo build --release
if errorlevel 1 exit /b 1
python tools\embed_exe_icon.py target\release\lightshade.exe LightShade.exe
if errorlevel 1 exit /b 1
python tools\embed_exe_icon.py --verify LightShade.exe LightShade.exe
if errorlevel 1 exit /b 1
echo Built LightShade.exe with its Windows application icon.
