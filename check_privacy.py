"""Offline checks for both permission levels, credential filtering and legacy grants."""
import json
import os
import sqlite3
import sys
from pathlib import Path
import tempfile
import threading

from check import Harness, Mock, ThreadingHTTPServer, requests
import check_mcp


def check(root, server):
    work = root / "project"
    work.mkdir()
    (work / "safe.txt").write_text("ordinary text", encoding="utf-8")
    (work / "notes.txt").write_text("Authorization: Bearer synthetic-token-0123456789")
    (work / "Cookies").write_text("private")
    (work / "History").write_text("private")
    (work / ".env.local").write_text("private")
    (work / "vault").mkdir()
    (work / "vault" / "keys").write_text("private")
    (work / "token.json").write_text("private")
    outside = root / "other"
    outside.mkdir()
    (outside / "test.txt").write_text("outside")
    env = {k: v for k, v in os.environ.items() if not k.startswith(
        ("MAGPIE_", "ARCO_", "ANTHROPIC_", "CLAUDE_", "CODEX_"))}
    env.update(MAGPIE_BASE_URL=f"http://127.0.0.1:{server.server_port}",
               MAGPIE_API_KEY="fake-key", ARCO_MAGPIE_HOME=str(root / "profiles"),
               USERPROFILE=str(root), HOME=str(root), LOCALAPPDATA=str(root / "local"),
               APPDATA=str(root / "roaming"), PRIVATE_TEST_TOKEN="do-not-inherit")
    c = Harness(root, env)
    try:
        def mode(result):
            return next(o for o in result["configOptions"] if o["id"] == "mode")

        def choose(value):
            result = c.call("session/set_config_option", dict(sessionId=sid, configId="mode", value=value))
            assert mode(result)["currentValue"] == value

        menu = mode(c.call("session/options", {}))
        assert menu["currentValue"] == "auto"
        assert [(item["value"], item["name"]) for item in menu["options"]][-2:] == [
            ("workspace-access", "Workspace Access"), ("full-access", "Full Access")]
        session = c.call("session/new", dict(cwd=str(work), additionalDirectories=[str(outside)]))
        assert mode(session) == menu
        sid = session["sessionId"]

        def tool(name, allow=False, asks=0, **args):
            before = c.asks
            c.prompt(sid, "builtin:" + json.dumps(dict(name=name, input=args)), allow=allow)
            assert c.asks - before == asks, name
            result = requests[-1]["messages"][-1]["content"][0]
            assert result["type"] == "tool_result"
            return result

        cmd = "if ($env:PRIVATE_TEST_TOKEN) { throw 'inherited' }; Write-Output 'clean-env'"
        choose("accept-edits")
        assert "clean-env" in tool("powershell", command=cmd, asks=1, allow="always")["content"]
        for choice in ("workspace-access", "full-access", "workspace-access"):
            choose(choice)
            restricted = choice == "workspace-access"
            assert "ordinary text" in tool("read_file", path="safe.txt")["content"]
            for f in ("Cookies", "History", ".env.local", "vault/keys", "token.json"):
                blocked = tool("read_file", path=f)
                assert blocked["is_error"] and "Protected path" in blocked["content"]
            for f in ("../other/test.txt", str(outside / "test.txt")):
                assert tool("read_file", path=f)["is_error"] == restricted
            assert not tool("write_file", path="result.txt", content="saved")["is_error"]
            assert "withheld" in tool("read_file", path="notes.txt")["content"]
            assert "synthetic-token-0123456789" not in json.dumps(c.events)
            assert "withheld" in tool("grep", pattern="Authorization")["content"]
            assert tool("computer_use", action="press", key="invalid-key", asks=int(restricted))["is_error"]
            for _ in range(2):
                assert "clean-env" in tool("powershell", command=cmd, asks=int(restricted), allow=True)["content"]
            redacted = tool("powershell", command="Write-Output ('Bearer synthetic-' + 'token-0123456789')",
                            asks=int(restricted), allow=True)
            assert not redacted["is_error"] and "withheld" in redacted["content"]
            assert "synthetic-token-0123456789" not in json.dumps(c.events)
            if restricted:
                assert tool("powershell", command=cmd, asks=1, allow="always")["is_error"]
                assert tool("powershell", command=cmd, asks=1)["is_error"]
        assert "synthetic-token-0123456789" not in json.dumps(requests)
        choose("full-access")
    finally:
        c.close()

    # A 0.9.0 privacy build used the same database ID as the official unrestricted mode.
    with sqlite3.connect(Path(env["ARCO_MAGPIE_HOME"]) / "history.sqlite3") as db:
        db.execute("PRAGMA user_version=1")
    db.close()
    for expected in ("workspace-access", "full-access"):
        c = Harness(root, env)
        try:
            resumed = c.call("session/resume", dict(cwd=str(work), sessionId=sid))
            assert mode(resumed)["currentValue"] == expected
            restricted = expected == "workspace-access"
            assert tool("powershell", command=cmd, asks=int(restricted))["is_error"] == restricted
            choose("full-access")
        finally:
            c.close()

    with ThreadingHTTPServer(("127.0.0.1", 0), check_mcp.Gateway) as gateway:
        threading.Thread(target=gateway.serve_forever, daemon=True).start()
        env["MAGPIE_BASE_URL"] = f"http://127.0.0.1:{gateway.server_port}"
        env["ARCO_MAGPIE_HOME"] = str(root / "mcp-profile")
        log = root / "mcp.log"
        server_spec = dict(name="local", command=sys.executable, env=[],
                           args=[str(Path(check_mcp.__file__).resolve()), "--server", str(log)])
        c = Harness(root, env)
        try:
            sid = c.call("session/new", dict(cwd=str(work), mcpServers=[server_spec]))["sessionId"]
            choose("workspace-access")
            for grant in (True, False, "always"):
                before = c.asks
                c.prompt(sid, "use mcp__local__look {}", allow=grant)
                result = check_mcp.requests[-1]["messages"][-1]["content"][0]
                assert c.asks == before + 1 and result["is_error"] == (grant is not True)
            assert log.read_text(encoding="utf-8").count("call look ") == 1
            choose("full-access")
            before = c.asks
            c.prompt(sid, "use mcp__local__look {}")
            assert c.asks == before and not check_mcp.requests[-1]["messages"][-1]["content"][0]["is_error"]
            assert log.read_text(encoding="utf-8").count("call look ") == 2
        finally:
            c.close()
            gateway.shutdown()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as d, ThreadingHTTPServer(("127.0.0.1", 0), Mock) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            check(Path(d), server)
        finally:
            server.shutdown()
    print("PASS privacy checks")
