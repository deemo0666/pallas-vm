#!/bin/sh
# corpus.sh <dir>: files that exercise ignore rules, hidden files, binary files, encodings and Unicode.
set -eu
rm -rf "$1"; mkdir -p "$1"; cd "$1"
mkdir -p src/deep/er docs .hidden node_modules/pkg build .git/objects "sp ace" 中文目录 linkdir
git init -q . 2>/dev/null || true
printf 'build/\n*.log\n!keep.log\n/docs/secret.md\n' > .gitignore
printf 'ignored-by-dot-ignore.txt\n' > .ignore
printf 'node_modules/\n' > src/.gitignore
printf 'alpha foo bar\nfoo123 中文测试 数字４２\nÉcole café ünï\n' > src/a.txt
printf 'fn main() { let foo = 1; }\n// TODO: 修复 foo_bar\n' > src/deep/main.rs
printf 'deeper foo\n\tindented\n' > src/deep/er/x.py
printf '# Title\nfoo in docs\n' > docs/readme.md
printf 'top secret foo\n' > docs/secret.md
printf 'hidden foo\n' > .hidden/h.txt
printf 'dot foo\n' > .env
printf 'module.exports = "foo"\n' > node_modules/pkg/index.js
mkdir -p src/node_modules && printf 'nested foo\n' > src/node_modules/n.js
printf 'built foo\n' > build/out.js
printf 'log foo\n' > app.log
printf 'kept foo\n' > keep.log
printf 'ignored foo\n' > ignored-by-dot-ignore.txt
printf 'ref foo\n' > .git/objects/x
printf 'space foo\n' > "sp ace/file name.txt"
printf '汉字 foo 文件\n' > 中文目录/文件.txt
printf 'foo\0binary\nfoo after nul\n' > bin.dat
printf 'crlf foo\r\nsecond\r\n' > crlf.txt
printf '\377\376f\0o\0o\0 \0u\0t\0f\0001\0006\0\n\0' > utf16.txt
printf 'bad \377\376 foo utf8\n' > invalid.txt
printf 'no newline foo' > nonl.txt
: > empty.txt
ln -s ../src/a.txt linkdir/link.txt
ln -s ../docs linkdir/docslink
i=0; for f in src/a.txt src/deep/main.rs src/deep/er/x.py docs/readme.md docs/secret.md .hidden/h.txt .env node_modules/pkg/index.js \
  src/node_modules/n.js build/out.js app.log keep.log ignored-by-dot-ignore.txt "sp ace/file name.txt" 中文目录/文件.txt bin.dat crlf.txt \
  utf16.txt invalid.txt nonl.txt empty.txt .gitignore .ignore src/.gitignore; do
  i=$((i+1)); touch -t "2026010112$(printf %02d $i)" "$f"
done
