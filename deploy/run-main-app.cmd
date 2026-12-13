@echo off
rem 只负责把 main-app 拉起来并写日志；由计划任务 "BN_agent main-app" 调用，
rem 这样进程不挂在任何终端/IDE 的作业对象上，关掉编辑器也不会被带走。
set HTTP_BIND=0.0.0.0:18080
set RUST_LOG=info
cd /d E:\BN_agent
E:\BN_agent\target\debug\main-app.exe >> E:\BN_agent\logs\main-app.out.log 2>> E:\BN_agent\logs\main-app.err.log
