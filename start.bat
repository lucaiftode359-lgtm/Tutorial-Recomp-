@echo off
cd /d "%~dp0"
if not exist "tutorial-runtime.exe" goto source
tutorial-runtime.exe %*
pause
exit /b

:source
set PATH=%USERPROFILE%\.cargo\bin;C:\users\xuser\.cargo\bin;%PATH%
set CARGO_HTTP_CHECK_REVOKE=false
set NO_COLOR=1
set CARGO_BUILD_JOBS=1
set RAYON_NUM_THREADS=1
set RUSTFLAGS=-C codegen-units=1 -C target-cpu=x86-64

cargo run --release -p tutorial-cli -- %*
pause