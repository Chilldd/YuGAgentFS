import os

from cow_lab import clone, commit, digest, git, init, log, put, root

p = root / "repo"
init(p)
git(p, "lfs", "install", "--local")
git(p, "config", "filter.lab.clean", "sed s/WORK/REPO/g")
git(p, "config", "filter.lab.smudge", "sed s/REPO/WORK/g")
put(
    p / ".gitattributes",
    "*.win text eol=crlf\n*.unix text eol=lf\n*.filtered filter=lab\n*.big filter=lfs diff=lfs merge=lfs -text\n",
)
put(p / ".gitignore", "cache/\n")
for name in ["a.win", "a.unix", "gone", "Name.txt"]:
    put(p / name, "first\n")
put(p / "a.filtered", "WORK\n")
put(p / "a.big", "payload" * 3000)
put(p / "asset", "binary" * 3000)
sub = root / "sub"
init(sub)
put(sub / "lib", "sub")
subhead = commit(sub)
git(p, "-c", "protocol.file.allow=always", "submodule", "add", sub, "module")
one = commit(p)
git(p, "switch", "-c", "feature")
git(p, "mv", "Name.txt", "temp")
git(p, "mv", "temp", "name.txt")
git(p, "rm", "gone")
put(p / "new", "second")
put(p / "a.unix", "second\n")
two = commit(p)
git(p, "switch", "main")


def check(w, head):
    assert git(w, "rev-parse", "HEAD") == head
    assert git(w, "write-tree") == git(p, "rev-parse", head + "^{tree}")
    assert not git(w, "status", "--porcelain") and not git(w, "diff")
    assert (w / "a.win").read_bytes() == b"first\r\n"
    assert (w / "a.unix").read_bytes() == (b"first\n" if head == one else b"second\n")
    assert (w / "a.filtered").read_bytes() == b"WORK\n"
    assert digest(w / "a.big") == digest(p / "a.big")
    assert ("Name.txt" if head == one else "name.txt") in os.listdir(w)
    assert (w / "gone").exists() == (head == one) and (w / "new").exists() == (
        head == two
    )
    assert not (w / "untracked").exists() and not (w / "cache").exists()
    git(w, "-c", "protocol.file.allow=always", "submodule", "update", "--init")
    assert git(w / "module", "rev-parse", "HEAD") == subhead
    assert not git(w, "status", "--porcelain")


def remove(w):
    git(w, "submodule", "deinit", "--all")
    git(p, "worktree", "remove", "--force", "--force", w)
    assert not w.exists()


w = root / "clean"
git(p, "worktree", "add", "--detach", w, one)
check(w, one)
# 对已完成原生检出的普通文件执行等值替换。
assert digest(w / "asset") == digest(p / "asset")
clone(p / "asset", w / "staged")
os.replace(w / "staged", w / "asset")
assert not git(w, "status", "--porcelain")
remove(w)
put(p / "untracked", "selected")
put(p / "cache/ignored", "unused")
put(p / "a.unix", "dirty\n")
put(p / "asset", "wrong" * 5000)
for name, ref in [("different", "feature"), ("same", one)]:
    w = root / name
    git(p, "worktree", "add", w, ref)
    check(w, two if ref == "feature" else one)
    assert (w / "asset").read_text() == "binary" * 3000
    if ref == "feature":
        assert git(w, "branch", "--show-current") == "feature"
    else:
        for rel in ["a.unix", "untracked"]:
            clone(p / rel, w / "staged")
            os.replace(w / "staged", w / rel)
        assert "+dirty" in git(w, "diff") and "?? untracked" in git(
            w, "status", "--porcelain"
        )
        assert git(w, "write-tree") == git(p, "rev-parse", one + "^{tree}")
        commit(w)
        assert git(p, "rev-parse", "HEAD") == one
    remove(w)
log("passed")
