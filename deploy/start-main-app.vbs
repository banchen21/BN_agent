' 以完全脱离当前会话的方式启动 main-app（父进程是 explorer/wscript，不受 IDE 任务作业对象影响）
' 用法：双击本文件，或 explorer.exe start-main-app.vbs
Set sh = CreateObject("WScript.Shell")
sh.CurrentDirectory = "E:\BN_agent"
sh.Run "cmd /c E:\BN_agent\deploy\run-main-app.cmd", 0, False
