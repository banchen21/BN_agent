@echo off
rem 本地文本向量服务（bge-small-zh-v1.5），供 memory-plugin 做语义召回。
rem port 8191；已占用时 python 会自己报错退出，不影响在跑的那个。
set RUST_LOG=info
cd /d E:\BN_agent\tools
E:\BN_agent\tools\embed-venv\Scripts\python.exe E:\BN_agent\tools\embed_server.py --port 8191 >> E:\BN_agent\logs\embed8191.out.log 2>> E:\BN_agent\logs\embed8191.err.log
