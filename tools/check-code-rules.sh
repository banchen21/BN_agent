#!/usr/bin/env bash
# 代码铁律自查（docs/CODE-RULES.md）
#
# 1. 死代码压制标注只许减少、不许增加；
# 2. 已经清掉的硬编码成品话术不许回归。
#
# 用法：bash tools/check-code-rules.sh
# CI 里同样跑这一步；本地提交前建议手动跑一次。

set -u
cd "$(dirname "$0")/.."

fail=0

# ── 1. 死代码压制标注 ───────────────────────────────────────────────────────
# 基线 = 2026-11-14 清理时剩余的历史遗留数量。只允许往下走：
# 哪天清完就把它改成 0，别让它涨回去。
BASELINE_SUPPRESS=19

suppress_hits=$(grep -rn 'allow(dead_code)' \
    --include='*.rs' main-app/src plugins plugin-interface 2>/dev/null)
suppress_count=$(printf '%s' "$suppress_hits" | grep -c . || true)

if [ "$suppress_count" -gt "$BASELINE_SUPPRESS" ]; then
    echo "✗ 死代码压制标注从 $BASELINE_SUPPRESS 涨到 $suppress_count：不许用 #[allow(dead_code)] 养死代码。"
    echo "$suppress_hits" | sed 's/^/    /'
    fail=1
else
    echo "✓ 死代码压制标注 $suppress_count / 基线 $BASELINE_SUPPRESS"
fi

# ── 2. 已清除的硬编码话术不许写回代码 ──────────────────────────────────────
# 这些句子只会出现在模型输出、人设文件或配置里；代码里再出现就是回归。
CANNED_PATTERNS=(
    '嗯，弄好了'
    '现在不太方便，晚点再说'
)

for pattern in "${CANNED_PATTERNS[@]}"; do
    hits=$(grep -rn --include='*.rs' --include='*.kt' --include='*.py' \
        -- "$pattern" main-app/src plugins android-app/app/src 2>/dev/null \
        | awk -F: '{
              code = $0
              sub(/^[^:]*:[0-9]+:/, "", code)
              gsub(/^[ \t]+/, "", code)
              # 注释里提到这些句子是允许的（说明为什么删掉它）
              if (code !~ /^(\/\/|#|\*|\/\*)/) print
          }')
    if [ -n "$hits" ]; then
        echo "✗ 代码里又出现了写死的话术「$pattern」："
        echo "$hits" | sed 's/^/    /'
        fail=1
    fi
done

if [ "$fail" -eq 0 ]; then
    echo "✓ 硬编码话术：未回归"
fi

exit "$fail"
