' 以脱离当前会话的方式启动「Agent 设备」模拟器（父进程是 explorer/wscript，
' 关掉终端或 IDE 都不会把它带走）。
' 用法：双击本文件，或 explorer.exe start-emulator.vbs
Set sh = CreateObject("WScript.Shell")
sh.CurrentDirectory = "E:\BN_agent"
sh.Run "cmd /c E:\BN_agent\deploy\run-emulator.cmd", 0, False
