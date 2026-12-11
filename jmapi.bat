@echo off
setlocal
cd /d "%~dp0"
if not defined JM_PROJECT_ROOT set "JM_PROJECT_ROOT=%~dp0"
if not exist "%JM_PROJECT_ROOT%\option.yml" if exist "%JM_PROJECT_ROOT%\option.example.yml" copy /y "%JM_PROJECT_ROOT%\option.example.yml" "%JM_PROJECT_ROOT%\option.yml" >nul
set "JMAPI_EXE=%~dp0jmapi-rust.exe"
if not exist "%JMAPI_EXE%" set "JMAPI_EXE=%~dp0target\release\jmapi-rust.exe"
if not exist "%JMAPI_EXE%" (
    echo Build first: cargo build --release --locked
    exit /b 1
)
"%JMAPI_EXE%"
