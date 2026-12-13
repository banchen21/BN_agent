@echo off
rem 启动「Agent 设备」用的 Android 模拟器（AVD: agent-device）。
rem
rem 为什么不带窗口：Agent 只用 adb 截图/点击，窗口只是多耗显存；需要肉眼看画面时，
rem 把下面的 -no-window 去掉重跑即可。
rem 为什么 -gpu swiftshader_indirect：这台机器用 -gpu host 启动会卡在
rem "QEMU2 CPU0 thread ... No response"，软件渲染反而能正常 boot。
rem 首次冷启动约 2~3 分钟，之后 adb 出现 emulator-5554 即为在线。
setlocal
cd /d "%LOCALAPPDATA%\Android\Sdk\emulator"
emulator.exe -avd agent-device -no-snapshot -no-boot-anim -no-audio ^
  -gpu swiftshader_indirect -no-window -cores 4 ^
  >> E:\BN_agent\logs\emulator.out.log 2>&1
endlocal
