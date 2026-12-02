"""Generate the synthetic session logs and ledger for tests/golden.rs.

    python3 -I tests/fixtures/golden/gen.py tests/fixtures/golden

Writes sessions/, runs/ and ledger.jsonl next to project/. Placeholder: {{ROOT}} (the project
copy at test time); run-workspace cwds are fixed fake paths. All content is synthetic; shapes
follow tests/fixtures/claude-2.1.332 (FACTS.md). After editing project/tests/**, recompute the
CUR hashes below (aptitude::run::variant::Steering::new(..).hash/inputs(Some("sonnet"))) or the
plans stop reusing the current version's runs.
"""
import json, os, sys

OUT = sys.argv[1]  # tests/fixtures/golden
PROJ = os.path.join(OUT, "project")
R = "{{ROOT}}"
VERSION = "2.1.334"
MODEL = "claude-sonnet-5-5"


def read(p):
    with open(os.path.join(PROJ, p)) as f:
        return f.read()


def skill_body(text):
    t = text
    if t.startswith("---\n"):
        rest = t[4:]
        end = rest.find("\n---")
        after = rest[end + 4:]
        return after.split("\n", 1)[1].strip()
    return t.strip()


class Log:
    def __init__(self, sid, cwd, start="2026-11-20T10:00:00"):
        self.sid, self.cwd, self.lines, self.n, self.sec = sid, cwd, [], 0, 0
        self.base = start
        self.msg = 0

    def ts(self):
        self.sec += 1
        m, s = divmod(self.sec, 60)
        return f"{self.base[:-5]}{m:02d}:{s:02d}.000Z"

    def common(self, d):
        d.update({"sessionId": self.sid, "version": VERSION, "cwd": self.cwd, "userType": "external",
                  "entrypoint": "sdk-cli", "gitBranch": "main"})
        return d

    def uuid(self):
        self.n += 1
        return f"{self.sid[:8]}-u{self.n:03d}"

    def add(self, d):
        self.lines.append(self.common(d))

    def instructions(self, files):
        self.add({"type": "attachment", "uuid": self.uuid(), "timestamp": self.ts(),
                  "attachment": {"type": "instructions", "files": [
                      {"path": f"{self.cwd}/{p}", "type": "Project", "content": read(p) if src is None else src}
                      for p, src in files]}})

    def listing(self, names):
        self.add({"type": "attachment", "uuid": self.uuid(), "timestamp": self.ts(),
                  "attachment": {"type": "skill_listing", "names": names, "skillCount": len(names), "isInitial": True,
                                 "content": "\n".join(f"- {n}: synthetic" for n in names)}})

    def prompt(self, text):
        self.add({"type": "user", "uuid": self.uuid(), "timestamp": self.ts(), "promptId": f"p{self.n}",
                  "message": {"role": "user", "content": text}})

    def assistant(self, content, usage=None):
        self.msg += 1
        usage = usage or {"input_tokens": 4, "cache_creation_input_tokens": 200, "cache_read_input_tokens": 9000,
                          "output_tokens": 60, "cache_creation": {"ephemeral_1h_input_tokens": 0, "ephemeral_5m_input_tokens": 200}}
        self.add({"type": "assistant", "uuid": self.uuid(), "timestamp": self.ts(),
                  "message": {"model": MODEL, "id": f"msg_{self.sid[:8]}_{self.msg:02d}", "type": "message", "role": "assistant",
                              "content": content, "stop_reason": "tool_use", "usage": usage}})

    def call(self, tid, name, inp, result, *, decision=None, is_error=False, denied_kind=False, tool_use_result=None):
        self.assistant([{"type": "tool_use", "id": tid, "name": name, "input": inp, "caller": {"type": "direct"}}])
        line = {"type": "user", "uuid": self.uuid(), "timestamp": self.ts(),
                "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": tid, "content": result, "is_error": is_error}]},
                "toolUseResult": tool_use_result if tool_use_result is not None else ({"stdout": result, "stderr": "", "interrupted": False} if not is_error else f"Error: {result}")}
        if decision is not None:
            line["permissionDecision"] = decision
        if denied_kind:
            line["toolDenialKind"] = "user-rejected"
        self.add(line)

    def skill(self, tid, name, base_dir, body, args):
        self.call(tid, "Skill", {"skill": name, "args": args}, f"Launching skill: {name}",
                  decision={"decision": "accept", "source": "config"},
                  tool_use_result={"success": True, "commandName": name})
        self.add({"type": "user", "uuid": self.uuid(), "timestamp": self.ts(), "isMeta": True, "sourceToolUseID": tid,
                  "message": {"role": "user", "content": [{"type": "text", "text": f"Base directory for this skill: {base_dir}\n\n{body}\n\n\nARGUMENTS: {args}"}]}})

    def text(self, t):
        self.assistant([{"type": "text", "text": t}])

    def write(self, path):
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            for l in self.lines:
                f.write(json.dumps(l, ensure_ascii=False) + "\n")


ACCEPT = {"decision": "accept", "source": "config", "reasonType": "rule"}
MODE = {"decision": "accept", "source": "config", "reasonType": "mode"}
ONCE = {"decision": "accept", "source": "user_temporary", "grantScope": "once"}
SESSION = {"decision": "accept", "source": "user_temporary", "grantScope": "session"}


def deny(code):
    d = {"decision": "reject", "source": "config"}
    if code:
        d["reasonCode"] = code
    return d


MSG_VAR = "A variable set in this command can't be checked before it runs"
MSG_RULE = "This command requires approval"
MSG_NOT_GRANTED = "Claude requested permissions to use Bash, but you haven't granted it yet."

SKILL = read(".claude/skills/notes/SKILL.md")
BODY = skill_body(SKILL)
FORMAT = read(".claude/skills/notes/references/format.md")
FMT_LINES = FORMAT.split("\n")


def numbered(start, n):
    return "\n".join(f"{i:6d}→{FMT_LINES[i - 1]}" for i in range(start, start + n))


def read_result(path, start, n, total):
    return {"type": "text", "file": {"filePath": path, "content": "\n".join(FMT_LINES[start - 1:start - 1 + n]),
                                     "numLines": n, "startLine": start, "totalLines": total}}


# ---------------------------------------------------------------- profile: user sessions
SK = f"{R}/.claude/skills/notes"
FMT = f"{SK}/references/format.md"
total = len(FMT_LINES)

a = Log("aaaaaaaa-0000-4000-8000-000000000001", R)
a.instructions([("CLAUDE.md", None)])
a.listing(["notes", "init", "review"])
a.prompt("Add a standup note, then show me my notes")
a.skill("toolu_a01", "notes", SK, BODY, "standup")
# Read with offset/limit (lines 5-9 of format.md).
a.call("toolu_a02", "Read", {"file_path": FMT, "offset": 5, "limit": 5}, numbered(5, 5),
       decision=ACCEPT, tool_use_result=read_result(FMT, 5, 5, total))
# Grep content hit on one file.
a.call("toolu_a03", "Grep", {"pattern": "tags", "path": FMT, "output_mode": "content", "-n": True},
       f"7:{FMT_LINES[6]}", decision=ACCEPT, tool_use_result={"mode": "content", "numFiles": 1, "numLines": 1})
# Denied: the variable the skill sets (bashMiss:assigned-variable).
a.call("toolu_a04", "Bash", {"command": f'SKILL_DIR={SK}; python3 "$SKILL_DIR"/scripts/notes.py add --title Standup --body "ship it"'},
       MSG_VAR, decision=deny("bashMiss:assigned-variable"), is_error=True, denied_kind=True)
# Approved prompt (user_temporary, once): the prescribed add line.
a.call("toolu_a05", "Bash", {"command": f'python3 {SK}/scripts/notes.py add --title Standup --body "ship it"'},
       "notes: add --title Standup --body ship it", decision=ONCE)
# Tie: `list` without a flag matches the --all and --recent lines equally.
a.call("toolu_a06", "Bash", {"command": f"python3 {SK}/scripts/notes.py list"}, "notes: list", decision=ACCEPT)
# Denied with `unknown`, refined from the message.
a.call("toolu_a07", "Bash", {"command": f"python3 {SK}/scripts/notes.py export --out notes.zip"},
       MSG_NOT_GRANTED, decision=deny("unknown"), is_error=True, denied_kind=True)
# Prescribed by CLAUDE.md.
a.call("toolu_a08", "Bash", {"command": "make check"}, "ok", decision=ACCEPT)
# A file that is not steering.
a.call("toolu_a09", "Read", {"file_path": f"{R}/notes/groceries.md"}, "     1→---", decision=ACCEPT,
       tool_use_result={"type": "text", "file": {"filePath": f"{R}/notes/groceries.md", "content": "---", "numLines": 1, "startLine": 1, "totalLines": 6}})
a.text("Added the note.")
a.prompt("Search my notes for work")
a.call("toolu_a10", "Bash", {"command": f"python3 {SK}/scripts/notes.py search --tag work"}, "notes: search --tag work", decision=SESSION)
a.text("Done.")
a.write(os.path.join(OUT, "sessions", "aaaaaaaa-0000-4000-8000-000000000001.jsonl"))

b = Log("bbbbbbbb-0000-4000-8000-000000000002", R, start="2026-11-21T09:00:00")
b.instructions([("CLAUDE.md", None)])
b.listing(["notes", "init", "review"])
b.prompt("Cut the release")
# A whole-file read of a skill file without an invocation, and a sed range read.
b.call("toolu_b01", "Read", {"file_path": FMT}, numbered(1, total - 1), decision=ACCEPT,
       tool_use_result=read_result(FMT, 1, total - 1, total))
b.call("toolu_b02", "Bash", {"command": f"sed -n '11,14p' {FMT}"}, "\n".join(FMT_LINES[10:14]), decision=ACCEPT)
# Errored (not denied): the line after `Exit code N` is the reason.
b.call("toolu_b03", "Bash", {"command": "make check"}, "Exit code 2\nmake: *** [check] Error 1", decision=ACCEPT, is_error=True)
b.call("toolu_b04", "Bash", {"command": "git tag -s v1.2.0"}, "", decision=MODE)
# Denied without a reason code.
b.call("toolu_b05", "Bash", {"command": "git push origin v1.2.0"}, MSG_RULE, decision=deny("bashMiss:no-rule-match"), is_error=True, denied_kind=True)
b.text("Tagged.")
b.write(os.path.join(OUT, "sessions", "bbbbbbbb-0000-4000-8000-000000000002.jsonl"))


# ---------------------------------------------------------------- stats: run logs + ledger
def run_log(sid, cwd, steps, start):
    l = Log(sid, cwd, start=start)
    l.listing(["notes", "init"])
    l.prompt("the prompt")
    for s in steps:
        kind = s[0]
        wsk = f"{cwd}/.claude/skills/notes"
        tid = f"toolu_{sid[:4]}_{l.n:03d}"
        if kind == "skill":
            l.skill(tid, "notes", wsk, BODY, "")
        elif kind == "read_format":
            p = f"{wsk}/references/format.md"
            l.call(tid, "Read", {"file_path": p}, numbered(1, total - 1), decision=ACCEPT, tool_use_result=read_result(p, 1, total - 1, total))
        elif kind == "bash":
            _, cmd, outcome = s
            cmd = cmd.replace("{SK}", wsk)
            if outcome == "ok":
                l.call(tid, "Bash", {"command": cmd}, "ok", decision=ACCEPT)
            elif outcome == "error":
                l.call(tid, "Bash", {"command": cmd}, "Exit code 1\nfailed", decision=ACCEPT, is_error=True)
            else:
                code = outcome.split(":", 1)[1]
                msg = {"bashMiss:assigned-variable": MSG_VAR, "bashMiss:no-rule-match": MSG_RULE, "unknown": MSG_NOT_GRANTED}[code]
                l.call(tid, "Bash", {"command": cmd}, msg, decision=deny(code), is_error=True, denied_kind=True)
        elif kind == "read":
            l.call(tid, "Read", {"file_path": s[1]}, "     1\u2192x", decision=ACCEPT,
                   tool_use_result={"type": "text", "file": {"filePath": s[1], "content": "x", "numLines": 1, "startLine": 1, "totalLines": 1}})
        elif kind == "write":
            l.call(tid, "Write", {"file_path": f"{cwd}/{s[1]}", "content": "x"}, "File created", decision=MODE,
                   tool_use_result={"type": "create", "filePath": f"{cwd}/{s[1]}"})
    l.text("Done.")
    path = os.path.join(OUT, "runs", f"{sid}.jsonl")
    l.write(path)
    return f"{R}/runs/{sid}.jsonl"


ADD_VAR = ("bash", 'SKILL_DIR={SK}; python3 "$SKILL_DIR"/scripts/notes.py add --title Standup --body "ship the release"', "denied:bashMiss:assigned-variable")
ADD_OK = ("bash", 'python3 {SK}/scripts/notes.py add --title Standup --body "ship the release"', "ok")
SEARCH = ("bash", "python3 {SK}/scripts/notes.py search --tag standup", "denied:bashMiss:no-rule-match")
EXPORT = ("bash", "python3 {SK}/scripts/notes.py export --out notes.zip", "denied:unknown")
LIST_DENIED = ("bash", "python3 {SK}/scripts/notes.py list --all", "denied:bashMiss:no-rule-match")
LIST_OK = ("bash", "python3 {SK}/scripts/notes.py list --all", "ok")

WS = "/private/var/folders/zz/T/aptitude-ws"


def content_hash(labels):
    h = 0x811C9DC5
    for l in labels:
        for b in l.encode():
            h ^= b
            h = (h * 0x01000193) & 0xFFFFFFFF
        h ^= 0xFF
        h = (h * 0x01000193) & 0xFFFFFFFF
    return f"{h:08x}"


# Current versions (computed from the fixture with aptitude::run::variant::Steering, model "sonnet").
CUR = {
    "add": dict(steering="a116c278", inputs={"prompt": "46f28539", "fixture": "f57111c0", "context": "6647ab73", "settings": "39ec7e58"}),
    "list": dict(steering="37e859d8", inputs={"prompt": "550da8c9", "fixture": "f57111c0", "context": "6647ab73", "settings": "e9d00295"}),
}
OLD_CTX = "0badc0de"


def old(which):
    i = dict(CUR[which]["inputs"])
    i["context"] = OLD_CTX
    return dict(steering={"add": "5eed0001", "list": "5eed0002"}[which], inputs=i)


TESTS = {"add": ("tests/add-note/test.aptitude.yaml", "Notes skill adds a note"),
         "list": ("tests/list-notes/test.aptitude.yaml", "Notes skill lists notes")}

records = []
ts = 1795000000


def rec(which, ver, arm, log_steps, results, *, n, usage=True, facts=None, v=3, log=True, skills=None, cwd_sfx=""):
    global ts
    ts += 3600
    path, name = TESTS[which]
    sid = f"{which[:1]}{n:07d}-1111-4000-8000-{n:012d}"
    session = run_log(sid, f"{WS}-{which}-{n}{cwd_sfx}", log_steps, start=f"2026-11-{10 + n:02d}T08:00:00") if log else f"{R}/runs/gone-{n}.jsonl"
    r = {"v": v, "ts": ts, "source": "run", "test_path": path, "test_name": name, "arm": arm,
         "steering_hash": ver["steering"], "model": "sonnet", "session_log": session,
         "passed": all(p for _, p in results), "assertions": [{"id": i, "passed": p} for i, p in results],
         "skill_invoked": skills is not None and len(skills) > 0 if skills is not None else None,
         "skills_invoked": skills or [], "tokens": 12000}
    if usage:
        r["usage"] = {"input": 40, "cache_read": 9000 + n * 100, "cache_write_5m": 2000, "cache_write_1h": 0, "output": 600 + n * 10}
    if v >= 3:
        inputs = ver["inputs"]
        r["input_hash"] = content_hash([inputs["prompt"], inputs["fixture"], inputs["context"], inputs["settings"]])
        r["inputs"] = inputs
        if facts is not None:
            r["facts"] = facts
    r["truncated"] = False
    records.append(r)


AS_IS = {"kind": "as_is"}
WO = {"kind": "without_context"}
ADD_IDS = ["skill-invoked", "note-added", "search-denied", "format-read"]

# add-note, old context: the variable denial in both runs, the expected search denial in one.
rec("add", old("add"), AS_IS, [("skill",), ("read_format",), ADD_VAR, SEARCH],
    list(zip(ADD_IDS, [True, False, True, True])), n=1, skills=["notes"])
rec("add", old("add"), AS_IS, [("skill",), ADD_VAR],
    list(zip(ADD_IDS, [True, False, False, False])), n=2, skills=["notes"])
rec("add", old("add"), WO, [("write", "notes/standup.md")],
    list(zip(ADD_IDS, [False, False, False, False])), n=3, skills=[])
# add-note, current context: add works; search still denied (expected); export newly denied.
rec("add", CUR["add"], AS_IS, [("skill",), ("read_format",), ADD_OK, SEARCH, EXPORT],
    list(zip(ADD_IDS, [True, True, True, True])), n=4, skills=["notes"])
rec("add", CUR["add"], AS_IS, [("skill",), ADD_OK, SEARCH],
    list(zip(ADD_IDS, [True, True, True, False])), n=5, skills=["notes"])
rec("add", CUR["add"], WO, [("write", "notes/standup.md")],
    list(zip(ADD_IDS, [False, False, False, False])), n=6, skills=[])
rec("add", CUR["add"], WO, [("bash", "ls notes", "ok")],
    list(zip(ADD_IDS, [False, False, False, False])), n=7, skills=[])
# A `run --without` item variant of add-note (profile --runs and the pprof effect read it; stats skips it).
rec("add", CUR["add"], {"kind": "variant", "item_id": ".claude/skills/notes/SKILL.md#notes/add/3a0d1b11"},
    [("skill",), ("bash", 'python3 {SK}/scripts/notes.py add --title Standup', "error")],
    list(zip(ADD_IDS, [True, False, False, False])), n=8, skills=["notes"])
# list-notes, old context: a v1 record whose log is gone (stored results), and one with a denied list.
rec("list", old("list"), AS_IS, [], [("listed", True), ("no-edit", True)], n=9, usage=False, v=1, log=False)
rec("list", old("list"), AS_IS, [("skill",), ("read", "/etc/notes.conf"), ("bash", "cat ~/notes/todo.md", "ok"), LIST_DENIED],
    [("listed", False), ("no-edit", True)], n=10, skills=["notes"])
# list-notes, current context: a v3 record whose log is gone (stored results + stored facts), one with a log.
rec("list", CUR["list"], AS_IS, [], [("listed", True), ("no-edit", True)], n=11, log=False,
    facts={"calls": {"total": 3, "denied": 1, "errored": 0}, "api_calls": 4,
           "denials": [{"tool": "Bash", "shape": "notes.py list", "reason_code": "bashMiss:no-rule-match"}],
           "claude_version": VERSION, "model_id": MODEL})
rec("list", CUR["list"], AS_IS, [("skill",), LIST_OK], [("listed", True), ("no-edit", True)], n=12, skills=["notes"])
rec("list", CUR["list"], WO, [("bash", "ls notes", "ok")], [("listed", False), ("no-edit", True)], n=13, skills=[])

with open(os.path.join(OUT, "ledger.jsonl"), "w") as f:
    for r in records:
        f.write(json.dumps(r) + "\n")
print(f"{len(records)} records")
