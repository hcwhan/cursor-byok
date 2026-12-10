#!/bin/sh
# Own the temporary workspace for the duration of the supplied benchmark.
set -eu
[ "$#" -gt 0 ] || { printf "Usage: %s COMMAND [ARG...] (temporary directory appended)\n" "$0" >&2; exit 2; }
root=$(mktemp -d /tmp/semble-bench.XXXXXXXX)
trap 'rm -rf "$root"' EXIT
mkdir "$root/source"
python3 - "$root/source" <<'PY'
import pathlib,sys
root=pathlib.Path(sys.argv[1])
for i in range(2400):
 d=root/f"pkg{i%32}"
 d.mkdir(exist_ok=True)
 suffix,body=[('rs',f'// 缓存回收 cache maintenance\npub fn refresh_cache_{i}() {{}}'),('ts',f'// 检查点 checkpoint\nexport function saveCheckpoint{i}() {{}}'),('md',f'# 缓存维护 {i}\n\nRelease unused pages and keep active checkpoints.')][i%3]
 (d/f'item{i}.{suffix}').write_text(body+'\n',encoding='utf8')
PY
"$@" "$root"
