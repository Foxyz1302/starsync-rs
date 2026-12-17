@echo off
rem Update this install from the signed Starsync RS release feed.
rem Whole-folder update when the signed manifest carries a bundle archive;
rem otherwise the standalone app executable. Needs Python 3 on PATH.
setlocal
set "ROOT=%~dp0"
set "STARSYNC_INSTALL_ROOT=%ROOT%"
where py >nul 2>nul
if not errorlevel 1 goto use_py
where python >nul 2>nul
if not errorlevel 1 goto use_python
echo update.bat needs Python 3 on PATH (py -3 or python) to verify and apply signed updates. 1>&2
exit /b 1
:use_py
py -3 "%ROOT%update.py" %*
exit /b %ERRORLEVEL%
:use_python
python "%ROOT%update.py" %*
exit /b %ERRORLEVEL%
