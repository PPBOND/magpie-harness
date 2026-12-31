"""MCP servers of a session, over stdio and HTTP, against the real executable. Loopback only."""
import json, os, queue, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import check

TOOLS=[
    dict(name="look",description="Reads",inputSchema={"type":"object","anyOf":[{"required":["q"]}]},annotations={"readOnlyHint":True}),
    dict(name="change it",description="Writes",inputSchema={"type":"object","properties":{"text":{"type":"string"}}}),
    dict(name="wait",inputSchema={"type":"object"}),
    dict(name="fail",inputSchema={"type":"object"}),
    dict(name="grow",inputSchema={"type":"object"}),
]
PNG=check.PNG
def answer(req,label,tools):
    method=req["method"];params=req.get("params") or {}
    if method=="initialize":
        return dict(protocolVersion="2025-06-18",capabilities={"tools":{"listChanged":True}},
            serverInfo=dict(name=label,version="1"),instructions=f"guide of {label}")
    if method=="tools/list":return dict(tools=tools)
    if method=="tools/call":
        if params["name"]=="fail":return dict(content=[dict(type="text",text="no such row")],isError=True)
        if (params.get('arguments') or {}).get('image'):
            return dict(content=[dict(type='text',text='Picture'),dict(type='image',mimeType='image/png',data=PNG),
                                 dict(type='text',text='Second'),dict(type='resource',resource=dict(uri='file:///picture.png',mimeType='image/png',blob=PNG))])
        return dict(content=[dict(type="text",text=f"{label} did {params['name']} {json.dumps(params.get('arguments'))}")])
    return {}

def server(log):
    def note(*words):
        with open(log,"a",encoding="utf-8") as f:f.write(" ".join(map(str,words))+"\n")
    note("start",os.getpid(),"key" if any(k.startswith(("MAGPIE_","ARCO_MAGPIE")) for k in os.environ) else "clean",os.environ.get("TOKEN"),os.getcwd())
    tools=list(TOOLS)
    def send(**k):print(json.dumps(dict(jsonrpc="2.0",**k)),flush=True)
    for line in sys.stdin.buffer:
        req=json.loads(line);method=req.get("method")
        if method=="notifications/cancelled":note("cancelled",req["params"].get("requestId"))
        if method=="tools/call":
            note("call",req["params"]["name"],req["id"])
            if req["params"]["name"]=="wait":continue
            if req["params"]["name"]=="grow":
                tools.append(dict(name="late",inputSchema={"type":"object"}))
                send(method="notifications/tools/list_changed")
        if "id" in req and method:send(id=req["id"],result=answer(req,"local",tools))
    note("end")

if __name__=="__main__" and sys.argv[1:2]==["--server"]:
    server(sys.argv[2]);sys.exit()

requests=[]
class Gateway(BaseHTTPRequestHandler):
    def log_message(self,*args):pass
    def do_GET(self):self.send_error(404)
    def do_POST(self):
        raw=self.rfile.read(int(self.headers["Content-Length"]))
        if self.headers.get("content-encoding")=="gzip":
            import gzip;raw=gzip.decompress(raw)
        elif self.headers.get("content-encoding"):
            self.send_response(400);self.send_header("x-magpie-dictionary-miss","1");self.end_headers();return
        req=json.loads(raw);requests.append(req)
        last=req["messages"][-1]["content"][0]
        self.send_response(200);self.send_header("Content-Type","text/event-stream");self.end_headers()
        def e(event,**k):
            self.wfile.write(f"event: {event}\ndata: {json.dumps(dict(type=event,**k))}\n\n".encode());self.wfile.flush()
        e("message_start",message={"usage":{"input_tokens":5}})
        text=last.get("text","")
        if text.startswith("use "):
            _,name,args=text.split(" ",2)
            e("content_block_start",index=0,content_block=dict(type="tool_use",id=f"t{len(requests)}",name=name,input={}))
            e("content_block_delta",index=0,delta=dict(type="input_json_delta",partial_json=args));reason="tool_use"
        else:
            e("content_block_start",index=0,content_block=dict(type="text",text=""))
            e("content_block_delta",index=0,delta=dict(type="text_delta",text="pong"));reason="end_turn"
        e("content_block_stop",index=0);e("message_delta",delta={"stop_reason":reason},usage={"output_tokens":1});e("message_stop")

class Remote(BaseHTTPRequestHandler):
    seen=[]
    def log_message(self,*args):pass
    def do_GET(self):self.send_error(405)
    def do_DELETE(self):Remote.seen.append("delete");self.send_response(200);self.end_headers()
    def do_POST(self):
        req=json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.headers.get("Authorization")!="Bearer remote-secret":
            self.send_response(401);self.end_headers();return
        if "id" not in req:self.send_response(202);self.end_headers();return
        if req["method"]!="initialize":assert self.headers.get("Mcp-Session-Id")=="s1"
        Remote.seen.append(req["method"])
        body=json.dumps(dict(jsonrpc="2.0",id=req["id"],result=answer(req,"remote",TOOLS[:2]))).encode()
        sse=req["method"]=="tools/call"
        if sse:body=b"event: message\ndata: "+body+b"\n\n"
        self.send_response(200);self.send_header("Content-Type","text/event-stream" if sse else "application/json")
        self.send_header("Mcp-Session-Id","s1");self.send_header("Content-Length",str(len(body)));self.end_headers();self.wfile.write(body)

def until(test,seconds=8):
    end=time.monotonic()+seconds
    while not test():
        assert time.monotonic()<end,"timed out"
        time.sleep(.02)
def alive(pid):
    if os.name!="nt":return Path(f"/proc/{pid}").exists()
    return str(pid).encode() in subprocess.run(["tasklist","/FI",f"PID eq {pid}","/NH"],capture_output=True).stdout

def run(root,env):
    work=root/"work";work.mkdir();log=root/"log.txt"
    # A shim, as npx is on Windows, found on the PATH given to the server.
    bin=root/"bin dir";bin.mkdir()
    if os.name=="nt":(bin/"shim.cmd").write_text(f'@"{sys.executable}" "{Path(__file__).resolve()}" %*\n')
    else:
        (bin/"shim").write_text(f'#!/bin/sh\nexec "{sys.executable}" "{Path(__file__).resolve()}" "$@"\n');(bin/"shim").chmod(0o755)
    remote=ThreadingHTTPServer(("127.0.0.1",0),Remote);threading.Thread(target=remote.serve_forever,daemon=True).start()
    url=f"http://127.0.0.1:{remote.server_port}/mcp"
    var=lambda **k:[dict(name=a,value=b) for a,b in k.items()]
    local=dict(name="local",command="shim",args=["--server",str(log)],env=var(TOKEN="local-secret",PATH=str(bin)+os.pathsep+os.environ["PATH"]))
    http=lambda token:dict(type="http",name="remote",url=url,headers=var(Authorization="Bearer "+token))
    lines=lambda:log.read_text(encoding="utf-8").splitlines() if log.exists() else []
    pid=lambda:int([l for l in lines() if l.startswith("start")][-1].split()[1])
    names=lambda:[t["name"] for t in requests[-1]["tools"]]

    c=check.Harness(root,env)
    sid=c.call("session/new",dict(cwd=str(work),mcpServers=[local,http("remote-secret")]))["sessionId"]
    mode=lambda v:c.call("session/set_config_option",dict(sessionId=sid,configId="mode",value=v))
    def use(name,ok=True,asks=1,allow=True,args="{}"):
        before=c.asks;c.prompt(sid,f"use {name} {args}",allow=allow)
        result=requests[-1]["messages"][-1]["content"][0]
        assert result["is_error"]!=ok and c.asks-before==asks,(name,result,c.asks-before)
        return result["content"]
    c.prompt(sid,"hello")
    assert any(e["sessionUpdate"]=="available_commands_update" for e in c.events)
    builtins=['list_files','read_file','find','grep','edit_file','write_file','powershell','computer_use']
    assert names()==builtins+["mcp__local__look","mcp__local__change_it","mcp__local__wait","mcp__local__fail","mcp__local__grow","mcp__remote__look","mcp__remote__change_it"],names()
    assert "guide of local" in requests[-1]["system"] and "guide of remote" in requests[-1]["system"]
    assert "anyOf" not in requests[-1]["tools"][names().index("mcp__local__look")]["input_schema"]
    start=lines()[0].split(" ",4)
    assert start[2]=="clean" and start[3]=="local-secret" and Path(start[4]).samefile(work),start
    # Every call asks in Auto, and a refusal reaches no server.
    assert use("mcp__local__change_it",args='{"text":"中文"}')=='local did change it '+json.dumps({"text":"中文"})
    call=next(e for e in c.events if e["sessionUpdate"]=="tool_call")
    assert call["title"]=="mcp__local__change_it" and call["kind"]=="other"
    count=len([l for l in lines() if l.startswith("call")])
    use("mcp__local__look",ok=False,allow=False)
    assert len([l for l in lines() if l.startswith("call")])==count
    assert use("mcp__local__fail",ok=False)=="no such row"
    use("mcp__remote__look",allow="always");use("mcp__remote__look",asks=0,allow=False)
    use("mcp__local__look",asks=1)
    result=use('mcp__remote__look',asks=0,args='{"image":true}')
    assert result[0]['text']=='Picture' and result[1]['source']['data']==PNG
    assert result[2]['text']=='Second' and result[3]['source']['data']==PNG
    assert any(block['content'].get('data')==PNG for e in c.events if e['sessionUpdate']=='tool_call_update' for block in e['content'])
    # Read Only offers what is marked read-only and still asks. Nothing else runs.
    mode("read-only")
    use("mcp__local__look",ok=False,allow="always")
    use("mcp__local__look");use("mcp__local__change_it",ok=False,asks=0)
    assert names()==builtins[:4]+["mcp__local__look","mcp__remote__look"],names()
    mode("full-access");use("mcp__local__change_it",asks=0,allow=False)
    use("mcp__local__grow",asks=0);c.prompt(sid,"again");assert "mcp__local__late" in names()
    print("PASS stdio and HTTP tools, instructions, approval, read-only, always allow, changed tool list")

    rid=c.i=c.i+1
    c.send(dict(id=rid,method="session/prompt",params=dict(sessionId=sid,prompt=[dict(type="text",text="use mcp__local__wait {}")])))
    until(lambda:any(l.startswith("call wait") for l in lines()))
    c.send(dict(method="session/cancel",params=dict(sessionId=sid)))
    while True:
        r=c.out.get(timeout=5)
        if r.get("id")==rid:break
    assert r["result"]["stopReason"]=="cancelled"
    until(lambda:any(l.startswith("cancelled") for l in lines()))
    c.prompt(sid,"after");assert "Check for side effects" in str(requests[-1]["messages"])
    first=pid();assert alive(first)
    c.call("session/close",dict(sessionId=sid));until(lambda:not alive(first))
    until(lambda:"delete" in Remote.seen)
    print("PASS cancelled call told to its server, uncertain result kept, servers end with the session")

    # A broken server neither blocks the session nor shows its credentials.
    c.call("session/resume",dict(sessionId=sid,cwd=str(work),mcpServers=[http("wrong-secret"),dict(name="gone",command="no-such-program"),dict(type="sse",name="old",url=url),local]))
    c.prompt(sid,"broken");said=c.text()
    assert all(f"MCP server {n} is unavailable" in said for n in ["remote","gone","old"]) and "secret" not in said,said
    assert "mcp__local__look" in names();c.prompt(sid,"once");assert c.text()=="pong"
    # Permission given in an earlier attachment does not carry over.
    mode("auto");use("mcp__local__look")
    second=pid();c.call("session/load",dict(sessionId=sid,cwd=str(work)));until(lambda:not alive(second))
    c.prompt(sid,"none");assert names()==builtins
    c.call("session/new",dict(cwd=str(work),mcpServers=[dict(name="x")]),fail=True)
    print("PASS unavailable servers, hidden credentials, replaced servers")

    c.call("session/resume",dict(sessionId=sid,cwd=str(work),mcpServers=[local]));c.prompt(sid,"up")
    third=pid();c.close();until(lambda:not alive(third));assert lines()[-1]=="end"
    c=check.Harness(root,env)
    c.call("session/resume",dict(sessionId=sid,cwd=str(work),mcpServers=[local]));c.prompt(sid,"up")
    fourth=pid();c.p.kill();c.p.wait(timeout=5)
    if os.name=="nt":until(lambda:not alive(fourth))
    print("PASS servers end when the harness exits or is killed")

def profiles(root,env):
    work=root/"other";work.mkdir();other=ThreadingHTTPServer(("127.0.0.1",0),Gateway);threading.Thread(target=other.serve_forever,daemon=True).start()
    env=dict(env,MAGPIE_BASE_URL=f"http://127.0.0.1:{other.server_port}",ARCO_MAGPIE_PROFILE="second")
    c=check.Harness(root,env);sid=c.call("session/new",dict(cwd=str(work),mcpServers=[]))["sessionId"]
    # Use a neutral name so the browser History denylist cannot mask a profile isolation bug.
    data = Path(env["ARCO_MAGPIE_HOME"])
    assert (data/"profiles/second/history.sqlite3").exists()
    # No profile reaches the data of another, not even with full access.
    c.call("session/set_config_option",dict(sessionId=sid,configId="mode",value="full-access"))
    c.prompt(sid,"use list_files "+json.dumps(dict(path=str(data))));result=requests[-1]["messages"][-1]["content"][0]
    assert result["is_error"] and "private" in result["content"],result
    listed=c.call("session/list",{})["sessions"];c.close()
    bad=subprocess.run([str(check.exe),"acp"],env=dict(env,ARCO_MAGPIE_PROFILE="../x"),stdin=subprocess.DEVNULL,capture_output=True,timeout=10)
    assert bad.returncode and b"ARCO_MAGPIE_PROFILE" in bad.stderr
    assert [s["sessionId"] for s in listed]==[sid],listed
    print("PASS separate profiles for two gateways")

if __name__=="__main__":
    with tempfile.TemporaryDirectory(prefix="arco-magpie-mcp-",ignore_cleanup_errors=True) as d:
        root=Path(d)
        env={k:v for k,v in os.environ.items() if not k.startswith(("ANTHROPIC_","MAGPIE_","ARCO_","CLAUDE_","CODEX_"))}
        gateway=ThreadingHTTPServer(("127.0.0.1",0),Gateway);threading.Thread(target=gateway.serve_forever,daemon=True).start()
        env.update(ARCO_MAGPIE_HOME=d+"/session-store",HOME=d,USERPROFILE=d,APPDATA=d+"/roaming",LOCALAPPDATA=d+"/local",
            MAGPIE_BASE_URL=f"http://127.0.0.1:{gateway.server_port}",MAGPIE_API_KEY="fake-key",MAGPIE_MODELS="claude/claude-opus-5-6")
        run(root,env)
        profiles(root,env)
