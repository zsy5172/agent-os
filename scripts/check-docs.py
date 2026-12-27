#!/usr/bin/env python3
"""文档检查（09）：开头的状态信息、仓库内链接和标题锚点，以及验收用例与测试的对应表。
只用标准库，不访问网络。

用法：scripts/check-docs.py [仓库根目录]。有问题时逐条列出并以 1 退出。
"""

import re
import sys
import unicodedata
from datetime import date
from pathlib import Path

STATUSES = {"canonical", "proposal", "implemented", "operations", "reference", "deprecated"}
# docs/CONTRIBUTING.md 的规定只用于工程设计与实现文档。
ENGINEERING = ("docs/proposals", "docs/implementation")

FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})")
LINK = re.compile(r"(?<!\\)\[(?:[^\[\]]|\[[^\[\]]*\])*\]\(\s*(<[^>]*>|[^()\s]*(?:\([^()\s]*\)[^()\s]*)*)(?:\s+\"[^\"]*\")?\s*\)")
REFERENCE = re.compile(r"^ {0,3}\[[^\]]+\]:\s+(\S+)", re.M)
HEADING = re.compile(r"^ {0,3}(#{1,6})\s+(.*?)\s*#*\s*$")
HTML_LINK = re.compile(r"<(?:a|img)\b[^>]*?\b(?:href|src)=\"([^\"]*)\"", re.I)
HTML_ID = re.compile(r"\b(?:id|name)=\"([^\"]+)\"", re.I)


def prose(text: str) -> list[str]:
    """去掉代码块和行内代码，行号不变。"""
    out, fence = [], None
    for line in text.splitlines():
        m = FENCE.match(line)
        if fence:
            if m and m[1][0] == fence[0] and len(m[1]) >= len(fence):
                fence = None
            out.append("")
        elif m:
            fence = m[1]
            out.append("")
        else:
            out.append(line)
    return out


def without_code(line: str) -> str:
    return re.sub(r"(`+)(?!`).*?(?<!`)\1(?!`)", "``", line)


def slug(title: str) -> str:
    """GitHub 的标题锚点：去掉标记，转小写，去掉标点，空格换成连字符。"""
    title = re.sub(r"!?\[((?:[^\[\]]|\[[^\[\]]*\])*)\]\([^)]*\)", r"\1", title)
    title = re.sub(r"<[^>]+>", "", title).replace("`", "").replace("*", "")
    keep = []
    for c in title.strip().lower():
        if c in " -" or c == "_" or unicodedata.category(c)[0] in "LN" or unicodedata.category(c) in ("Mn", "Mc", "Pc"):
            keep.append("-" if c == " " else c)
    return "".join(keep)


def anchors(text: str) -> set[str]:
    seen: dict[str, int] = {}
    out = set()
    for line in prose(text):
        out.update(HTML_ID.findall(line))
        m = HEADING.match(line)
        if m:
            s = slug(m[2])
            n = seen.get(s, 0)
            seen[s] = n + 1
            out.add(f"{s}-{n}" if n else s)
    return out


def front_matter(text: str) -> dict[str, str] | None:
    m = re.match(r"---\n(.*?)\n---\n", text, re.S)
    if not m:
        return None
    pairs = (line.split(":", 1) for line in m[1].splitlines() if ":" in line)
    return {k.strip(): v.strip() for k, v in pairs}


def check_status(rel: str, text: str) -> list[str]:
    fm = front_matter(text)
    if fm is None:
        return [f"{rel}:1: 开头缺少 doc_status、doc_owner 和 status_reviewed"]
    out = []
    status = fm.get("doc_status", "")
    if status not in STATUSES:
        out.append(f"{rel}: doc_status 是“{status}”，应为 {'、'.join(sorted(STATUSES))} 之一")
    if not fm.get("doc_owner"):
        out.append(f"{rel}: 缺少 doc_owner")
    try:
        date.fromisoformat(fm.get("status_reviewed", ""))
    except ValueError:
        out.append(f"{rel}: status_reviewed 应为 YYYY-MM-DD")
    return out


def check(root: Path) -> list[str]:
    files = sorted([*root.glob("*.md"), *(root / "docs").rglob("*.md")])
    texts = {f: f.read_text(encoding="utf-8") for f in files}
    known = {f: anchors(t) for f, t in texts.items()}
    problems = []
    for f, text in texts.items():
        rel = f.relative_to(root).as_posix()
        if rel.startswith(ENGINEERING):
            problems += check_status(rel, text)
        body = [without_code(line) for line in prose(text)]
        for n, line in enumerate(body, 1):
            targets = LINK.findall(line) + REFERENCE.findall(line) + HTML_LINK.findall(line)
            for target in targets:
                target = target.strip("<>")
                if re.match(r"[a-z][a-z0-9+.-]*:|//", target, re.I):
                    continue
                path, _, anchor = target.partition("#")
                to = (f.parent / path).resolve() if path else f
                if not to.is_relative_to(root):
                    problems.append(f"{rel}:{n}: {target} 指到仓库外")
                elif not to.exists():
                    problems.append(f"{rel}:{n}: 找不到 {target}")
                elif anchor and to.suffix == ".md" and anchor not in known.get(to, anchors(to.read_text(encoding="utf-8"))):
                    problems.append(f"{rel}:{n}: {target} 没有这个标题")
    return problems


def check_acceptance(root: Path) -> list[str]:
    """12 的每个验收用例都在对应表里，表里写到的文件都存在。"""
    plan = root / "docs/proposals/12-implementation-plan.md"
    table = root / "docs/implementation/acceptance.md"
    if not plan.exists() or not table.exists():
        return []
    rel = table.relative_to(root).as_posix()
    wanted = {int(n) for n in re.findall(r"^\| A(\d+) \|", plan.read_text(encoding="utf-8"), re.M)}
    problems, listed = [], set()
    for n, line in enumerate(table.read_text(encoding="utf-8").splitlines(), 1):
        cells = [c.strip() for c in line.split("|")]
        if len(cells) < 4 or not re.match(r"A\d", cells[1]):
            continue
        for a, b in re.findall(r"A(\d+)(?:–A(\d+))?", cells[1]):
            listed.update(i for i in range(int(a), int(b or a) + 1) if not b or i in wanted)
        for f in re.findall(r"`([^`]+\.(?:rs|ts|sh|py))`", cells[2]):
            base = root if f.startswith(("web/", "scripts/")) else root / "crates/agent-os"
            if not (base / f).exists():
                problems.append(f"{rel}:{n}: 找不到 {f}")
    problems += [f"{rel}: 缺少 A{i:02}" for i in sorted(wanted - listed)]
    problems += [f"{rel}: A{i:02} 不在 12 里" for i in sorted(listed - wanted)]
    return problems


def main() -> int:
    root = Path(sys.argv[1] if len(sys.argv) > 1 else Path(__file__).parent.parent).resolve()
    problems = check(root) + check_acceptance(root)
    for p in problems:
        print(p)
    if problems:
        print(f"共 {len(problems)} 处问题")
        return 1
    print("文档检查通过")
    return 0


if __name__ == "__main__":
    sys.exit(main())
