@echo off
setlocal EnableExtensions DisableDelayedExpansion
if not "%~1"=="" if /i not "%~1"=="check" set "VICTORY_GAME_EXE=%~1"
if not defined VICTORY_GAME_EXE set "VICTORY_GAME_EXE=C:\GTA6\game_scarlett_master.exe"
if not exist "%~dp0victory.exe" (
  echo victory.exe is missing beside this script. 1>&2
  exit /b 2
)
if exist "%~dp0D3D12Core.dll" (
  echo Remove D3D12Core.dll from this folder; victory.exe uses the system Direct3D 12. 1>&2
  exit /b 3
)
if /i not "%~1"=="check" if not exist "%VICTORY_GAME_EXE%" (
  echo Pass the path to your own game_scarlett_master.exe, or set VICTORY_GAME_EXE. 1>&2
  exit /b 2
)
set "home=%~dp0home"
set "data=%~dp0data"
set "cache=%LOCALAPPDATA%\victory\cache"
if not exist "%home%" mkdir "%home%"
if not exist "%data%" mkdir "%data%"
set args="play" "%VICTORY_GAME_EXE%" "--series-s" "--res" "1440" "--dlss" "off" "--fps" "1000" "--no-framegen-ready" "--set" "VICTORY_WARMUP_RESTART=0" "--set" "VICTORY_LOG=info,stats=info" "--set" "VICTORY_KBM_PROMPTS=1" "--set" "VICTORY_MOUSE_CAPTURE=0" "--set" "VICTORY_MOUSE_WARP=0" "--set" "VICTORY_FFX_GPU_RESIDENT=1" "--set" "VICTORY_BUFFER_BOUNDARIES=1" "--set" "VICTORY_PERF_GRAPH=1" "--set" "VICTORY_PRESENT_TIMES=1" "--set" "VICTORY_BUFFER_TRAFFIC=1" "--set" "VICTORY_DATA_DIR=%data%" "--set" "VICTORY_CACHE_DIR=%cache%" "--set" "VICTORY_HOME=%home%"
if /i "%~1"=="check" goto :check
pushd "%home%" || exit /b 2
"%~dp0victory.exe" %args%
set "result=%errorlevel%"
popd
exit /b %result%
:check
echo Runner: %~dp0victory.exe
echo Plugins: %~dp0plugins
echo Game: %VICTORY_GAME_EXE%
echo Arguments: %args%
exit /b 0
