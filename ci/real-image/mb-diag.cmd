@echo off
rem Runs inside Windows Setup (WinPE) from the answer drive, started by an
rem asynchronous command of the answer file: records what Setup can see of
rem the boot medium, for the real-image test report, then keeps copying
rem Setup's logs (mb-logcopy.cmd).
set OUT=%1\diag.txt
echo == drives holding Windows setup sources> %OUT%
for %%v in (C D E F G H I J K L M N O P Q R S T U V W Y Z) do if exist %%v:\sources\install.* echo MB-WIN-SOURCE %%v:>> %OUT%
echo == mountvol>> %OUT%
mountvol>> %OUT% 2>&1
echo list disk> X:\mb-dp.txt
echo list volume>> X:\mb-dp.txt
>>X:\mb-dp.txt echo select disk 0
echo detail disk>> X:\mb-dp.txt
>>X:\mb-dp.txt echo select disk 1
echo detail disk>> X:\mb-dp.txt
echo list partition>> X:\mb-dp.txt
>>X:\mb-dp.txt echo select disk 2
echo detail disk>> X:\mb-dp.txt
echo list partition>> X:\mb-dp.txt
echo == diskpart>> %OUT%
diskpart /s X:\mb-dp.txt>> %OUT% 2>&1
echo == end>> %OUT%
start /min "" cmd /c %1\mb-logcopy.cmd %1
