@echo off
rem Started in the background by mb-diag.cmd: keeps copies of the Setup logs
rem on the diagnostics drive, so they survive a failed Setup. The drive is
rem looked up on each pass: Setup re-letters drives when it partitions the
rem target disk.
set /a N=0
:loop
set /a N+=1
set D=
for %%v in (C D E F G H I J K L M N O P Q R S T U V W Y Z) do if exist %%v:\mb-diag.cmd set D=%%v:
if not defined D goto wait
copy /y X:\Windows\Panther\setupact.log %D%\setupact.log >nul 2>&1
copy /y X:\Windows\Panther\setuperr.log %D%\setuperr.log >nul 2>&1
copy /y X:\$WINDOWS.~BT\Sources\Panther\setupact.log %D%\setupact2.log >nul 2>&1
for %%v in (C D E F G H I J K L M N O P Q R S T U V W Y Z) do if exist %%v:\$WINDOWS.~BT\Sources\Panther\setupact.log copy /y %%v:\$WINDOWS.~BT\Sources\Panther\setupact.log %D%\setupact3.log >nul 2>&1
rem Every 10th pass: every Setup log in Windows PE's RAM drive, wherever
rem Setup moved it (copies found1.log..., their paths in logpaths.txt; dir /s, as
rem Windows PE has no where.exe).
set /a M=N %% 10
if not "%M%"=="1" goto wait
dir /s /b X:\setup*.log >%D%\logpaths.txt 2>nul
set /a K=0
for /f "usebackq delims=" %%f in ("%D%\logpaths.txt") do call :grab "%%f"
:wait
ping -n 3 127.0.0.1 >nul
rem Bounded, in case Setup waits for it.
if %N% lss 300 goto loop
exit /b 0

:grab
set /a K+=1
copy /y %1 %D%\found%K%.log >nul 2>&1
exit /b 0
