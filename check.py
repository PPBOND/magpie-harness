"""Black-box checks for the actual Windows binary. No real profiles, network or key by default."""
import sys, os, time, json, subprocess, tempfile, threading, queue, sqlite3, gzip
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

exe=Path(os.environ.get("HARNESS_EXE", "target/release/arco-magpie.exe")).resolve()
requests=[]
encodings=[]
class Mock(BaseHTTPRequestHandler):
    def log_message(self,*args): pass
    def do_GET(self):
        if self.path=="/v1/models":
            self.server.catalogues=getattr(self.server,"catalogues",0)+1
            if not getattr(self.server,"models",None):
                self.send_error(404);return
            data=self.server.models
        elif self.path=="/v1/magpie/quotas":
            data=[dict(provider="claude",user="private-account",windows=[
                dict(name="5 hours",remaining=80),dict(name="7 days",used=12)])]
        else:
            self.send_error(404);return
        assert self.headers.get('authorization')=='Bearer fake-key'
        self.send_response(200);self.end_headers()
        self.wfile.write(json.dumps(dict(data=data)).encode())
    def do_POST(self):
        assert self.path=="/v1/messages"
        assert self.headers.get("authorization")=="Bearer fake-key"
        raw=self.rfile.read(int(self.headers["Content-Length"]))
        enc=self.headers.get("content-encoding")
        encodings.append(enc)
        if enc=="dcz":
            assert raw[:8]==bytes.fromhex('5e2a4d1820000000')
            self.send_response(400)
            self.send_header("x-magpie-dictionary-miss","1")
            self.end_headers()
            return
        if enc=="gzip":raw=gzip.decompress(raw)
        req=json.loads(raw);requests.append(req)
        last=req['messages'][-1]['content']
        q=last[0].get('text','') if isinstance(last,list) else last
        if getattr(self.server,"fail_follow_up",False) and isinstance(last,list) and last[0]["type"]=="tool_result":
            self.server.fail_follow_up=False
            self.send_response(529);self.end_headers();return
        if q=="limit":
            self.send_response(429);self.end_headers();return
        self.send_response(200)
        self.send_header("Content-Type","text/event-stream")
        if self.headers.get("X-Magpie-Keep-Body"):
            import base64,hashlib
            self.send_header('x-magpie-kept-body',':'+base64.b64encode(hashlib.sha256(raw).digest()).decode()+':')
        self.end_headers()
        def e(event,**k):
            self.wfile.write(("event: "+event+"\ndata: "+json.dumps(dict(type=event,**k))+"\n\n").encode())
            self.wfile.flush()
        e("message_start",message={"usage":{"input_tokens":600}})
        if q=="crash":
            time.sleep(4)
            return
        if q=="delay":time.sleep(5);return
        if q=="partial":return
        if q=="crlf":
            e('content_block_start',index=0,content_block={"type":"tool_use","id":"crlf","name":"edit_file","input":{}})
            args=json.dumps(dict(path="lines.txt",old_text="one\ntwo",new_text="a\nb"))
            e('content_block_delta',index=0,delta={"type":"input_json_delta","partial_json":args})
            reason="tool_use"
        elif q.startswith("tool:"):
            name,path=q[5:].split(":",1)
            e('content_block_start',index=0,content_block={"type":"tool_use","id":"tool_1","name":name,"input":{}})
            args=json.dumps(dict(path=path,old_text="",new_text="sample"))
            e('content_block_delta',index=0,delta={"type":"input_json_delta","partial_json":args})
            reason="tool_use"
        elif q in ["create","deny","escape","edit","bad","pending"]:
            path="../outside.txt" if q=="escape" else q+".txt" if q!="edit" else "create.txt"
            e('content_block_start',index=0,content_block={"type":"tool_use","id":"tool_1","name":"edit_file","input":{}})
            args=json.dumps(dict(path=path,old_text="abc" if q=="edit" else "",new_text="done" if q=="edit" else "abc"))
            e('content_block_delta',index=0,delta={"type":"input_json_delta","partial_json":args})
            reason="tool_use"
        else:
            e("content_block_start",index=0,content_block={"type":"text","text":""})
            txt="checkpoint" if "tools" not in req else "pong"
            e('content_block_delta',index=0,delta={"type":"text_delta","text":txt})
            reason="end_turn"
        e('content_block_stop',index=0)
        e('message_delta',delta={"stop_reason":reason},usage={"output_tokens":3})
        e('message_stop')

class Harness:
    def __init__(self,base,env):
        self.p=subprocess.Popen([str(exe),'acp'],env=env,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,cwd=base)
        self.out=queue.Queue()
        def listen():
            for line in self.p.stdout:self.out.put(json.loads(line))
            self.out.put(None)
        threading.Thread(target=listen,daemon=True).start()
        self.i=0;self.events=[];self.asks=0
        r=self.call("initialize",dict(protocolVersion=1,clientCapabilities={}))
        assert r["agentCapabilities"]["loadSession"]
    def send(self,obj):
        self.p.stdin.write((json.dumps(dict(jsonrpc="2.0",**obj))+"\n").encode());self.p.stdin.flush()
    def call(self,method,params,allow=False,fail=False,timeout=15):
        self.i+=1
        self.send(dict(id=self.i,method=method,params=params))
        self.events=[]
        while True:
            r=self.out.get(timeout=timeout)
            if r is None:raise RuntimeError("unexpected exit "+str(self.p.poll()))
            if r.get("method")=="session/request_permission":
                self.asks+=1
                self.send(dict(id=r["id"],result={"outcome":{"outcome":"selected","optionId":allow if isinstance(allow,str) else "allow" if allow else "deny"}}))
            elif r.get("method")=="session/update":self.events.append(r['params']['update'])
            else:
                assert r["id"]==self.i
                if fail:
                    assert "error" in r
                    return r["error"]
                if "error" in r:raise RuntimeError(r["error"]["message"][:155])
                return r["result"]
    def text(self):
        return ''.join(e['content'].get('text','')for e in self.events if e['sessionUpdate']=='agent_message_chunk')
    def prompt(self,id,question,**kw):
        return self.call("session/prompt",dict(sessionId=id,prompt=[{"type":"text","text":question}]),**kw)
    def close(self):
        self.p.stdin.close();self.p.wait(timeout=6)
        assert self.p.returncode==0

def recovery(root,env,server):
    a=root/'work';a.mkdir()
    c=Harness(root,env)
    sid=c.call("session/new",dict(cwd=str(a)))["sessionId"]
    server.fail_follow_up=True
    c.prompt(sid,"create",allow=True,fail=True)
    assert (a/'create.txt').read_text()=='abc'
    c.close()
    c=Harness(root,env)
    c.call("session/load",dict(cwd=str(a),sessionId=sid))
    assert 'No automatic retry' in c.text()
    c.prompt(sid,'continue')
    request=requests[-1]
    assert 'create.txt' in str(request['messages']) and request['messages'][2]['content'][0]['type']=='tool_result'
    assert request['max_tokens']==128000 and c.asks==0
    for sep in ['\r\n','\n']:
        path=a/'lines.txt'
        path.write_bytes(f'one{sep}two{sep}'.encode())
        c.prompt(sid,'crlf',allow=True)
        assert path.read_bytes()==f'a{sep}b{sep}'.encode()
    rid=c.i+1
    c.send(dict(id=rid,method='session/prompt',params=dict(sessionId=sid,prompt=[dict(type='text',text='delay')])))
    deadline=time.monotonic()+3
    while requests[-1]['messages'][-1]['content'][0].get('text')!='delay' and time.monotonic()<deadline:time.sleep(.01)
    c.send(dict(id=rid+1,method='session/close',params=dict(sessionId=sid)))
    replies={}
    while len(replies)<2:
        r=c.out.get(timeout=4)
        if 'id' in r:replies[r['id']]=r['result']
    assert replies[rid]['stopReason']=='cancelled' and replies[rid+1]=={}
    c.close()
    print('PASS durable interrupted edit, no implicit replay, LF/CRLF, close in flight')

def discovery(root,env,server):
    env['ARCO_MAGPIE_USAGE_DIR']=str(root/'counts')
    server.models=[dict(id="claude/claude-"+name,reasoning_levels=["low","high","max"]) for name in ["opus-5-6","sonnet-5-6","fable-5-2","opus-5-5"]]
    for _ in range(2):
        c=Harness(root,env)
        try:
            options=c.call('session/options',{})['configOptions']
            models=next(o for o in options if o['id']=='model')['options']
            assert len(models)==4 and models[0]==dict(name='claude/opus 5.6',value='claude/claude-opus-5-6')
            assert models[1]['name']=='claude/sonnet 5.6'
            if not _:
                sid=c.call("session/new",dict(cwd=str(root)))['sessionId']
                c.prompt(sid,'not in ledger')
                path=root/'counts'/(sid+'.jsonl')
                deadline=time.monotonic()+3
                while (not path.exists() or not path.stat().st_size) and time.monotonic()<deadline:time.sleep(.01)
                raw=path.read_text(encoding='utf-8')
                assert 'not in ledger' not in raw and 'fake-key' not in raw
                assert json.loads(raw)['input']==600 and json.loads(raw)['output']==3
            assert [v['value'] for v in next(o for o in options if o['id']=='effort')['options']]==['low','high','max']
        finally:c.close()
    assert server.catalogues==1
    result=subprocess.check_output([str(exe),'--quota'],env=env,cwd=root)
    assert b'private-account' not in result and [r['usedPercent'] for r in json.loads(result)]==[20,12]
    print('PASS discovery, cached restart, labels, quota windows and account privacy')

def permissions(root,env):
    workspace=root/'project';workspace.mkdir()
    (workspace/'source.txt').write_text('hello')
    c=Harness(root,env)
    new=lambda:c.call("session/new",dict(cwd=str(workspace)))
    mode=lambda result:next(o for o in result["configOptions"] if o["category"]=="mode")["currentValue"]
    assert mode(c.call('session/options',{}))=='auto'
    s=new();assert mode(s)=='auto'
    sid=s["sessionId"]
    def choose(v):
        return c.call("session/set_config_option",dict(sessionId=sid,configId="mode",value=v))
    def tool(name,path,ok,asks=0,allow=False):
        before=c.asks
        c.prompt(sid,f'tool:{name}:{path}',allow=allow)
        result=requests[-1]["messages"][-1]["content"][0]
        assert result["is_error"] != ok and c.asks-before==asks,(name,path,result,c.asks-before)
    tool("read_file","source.txt",True)
    tool("edit_file","denied.txt",False,1)
    tool("edit_file","ok.txt",True,1,True)
    tool("read_file","../ok.txt",False)
    assert mode(choose("read-only"))=="read-only"
    tool("list_files",".",True)
    tool("edit_file","no.txt",False,allow=True)
    assert not (workspace/'no.txt').exists() and not (workspace/'denied.txt').exists()
    assert all(t["name"]!="edit_file" for t in requests[-1]["tools"])
    assert mode(choose("full-access"))=="full-access"
    outside=root/'outside.txt'
    tool("edit_file",outside,True)
    assert outside.read_text()=="sample"
    tool("read_file","../outside.txt",True)
    tool("list_files",root,True)
    tool("read_file",root/'history'/'history.sqlite3',False)
    assert mode(new())=="auto"
    c.close()
    c=Harness(root,env)
    resume=lambda:c.call('session/resume',dict(sessionId=sid,cwd=str(workspace)))
    assert mode(resume())=='full-access'
    c.call('session/set_config_option',dict(sessionId=sid,configId='mode',value='bad'),fail=True)
    assert mode(resume())=='full-access'
    assert mode(choose("auto"))=="auto"
    tool("read_file",outside,False)
    c.close()
    print("PASS permissions, scoped defaults, approval, absolute and relative local paths, restart, downgrade")

def test(root,env):
    a=root/'a';b=root/'b';a.mkdir();b.mkdir()
    c=Harness(root,env)
    new=lambda folder:c.call("session/new",dict(cwd=str(folder),mcpServers=[]))["sessionId"]
    s=new(a)
    c.prompt(s,"/remember use Cargo for builds")
    assert not requests
    c.prompt(s,"/remember use Cargo for builds")
    c.prompt(s,"/memory")
    assert c.text().count("Cargo")==1
    c.prompt(s,"project one")
    assert c.text()=="pong" and "Cargo" in requests[-1]["system"]
    c.call("session/prompt",dict(sessionId=s,prompt=[{"type":"text","text":"中文历史测试"},{"type":"image","mimeType":"image/png","data":"aGVsbG8="}]))
    assert requests[-1]["messages"][-1]["content"][1]["source"]["media_type"]=="image/png"
    c.prompt(s,"/history 中文历史");assert "No matches" not in c.text()
    x=new(b);c.prompt(x,"project two")
    assert "Cargo" not in json.dumps(requests[-1])
    c.call("session/load",dict(sessionId=s,cwd=str(b)),fail=True)
    c.call("session/set_config_option",dict(sessionId=s,configId="effort",value="max"))
    c.prompt(s,"deny")
    assert not (a/'deny.txt').exists() and requests[-1]["messages"][-1]["content"][0]['is_error']
    c.prompt(s,"escape",allow=True);assert not (root/'outside.txt').exists()
    c.prompt(s,"create",allow=True);assert (a/'create.txt').read_text()=="abc"
    c.prompt(s,"edit",allow=True);assert (a/'create.txt').read_text()=="done"
    c.prompt(s,"partial",fail=True)
    before=len(requests);c.prompt(s,"limit",fail=True);assert len(requests)==before+1
    c.prompt(s,"/compact");assert "Checkpoint saved" in c.text()
    c.prompt(s,"resume")
    assert "checkpoint" in requests[-1]["system"] and "partial" not in str(requests[-1]["messages"])
    assert requests[-1]["output_config"]["effort"]=="max"
    c.prompt(s,'x'*20000)
    c.prompt(s,'next')
    assert encodings[-3:]==["gzip","dcz","gzip"], encodings
    c.close()
    c=Harness(root,env)
    c.call('session/resume',dict(sessionId=s,cwd=str(a)))
    c.prompt(s,'new process')
    assert encodings[-2:]==["dcz","gzip"],encodings
    assert not any(m.get("content")==[] for m in requests[-1]["messages"])
    def cancel():
        time.sleep(.18)
        c.send(dict(method="session/cancel",params={"sessionId":s}))
    threading.Thread(target=cancel,daemon=True).start()
    assert c.prompt(s,"delay")["stopReason"]=="cancelled"
    c.close()
    c=Harness(root,env)
    assert len(c.call("session/list",{"cwd":str(a)})['sessions'])==1
    c.call("session/load",dict(sessionId=s,cwd=str(a)))
    assert 'pong' in c.text() and 'cancelled' in c.text() and "failed" in c.text()
    c.prompt(s,"/history project")
    assert "project one" in c.text() or 'remember' in c.text()
    c.prompt(s,"/memory");assert 'Cargo' in c.text()
    c.prompt(s,"/forget 1")
    c.prompt(s,"/memory");assert 'Cargo' not in c.text()
    c.prompt(s,'after restart');assert 'delay' not in str(requests[-1]['messages'])
    c.call("session/delete",dict(sessionId=x))
    assert len(c.call("session/list",{})["sessions"])==1
    c.send(dict(id=1001,method="session/prompt",params=dict(sessionId=s,prompt=[{"type":"text","text":"crash"}])))
    deadline=time.monotonic()+5
    while time.monotonic()<deadline and requests[-1]["messages"][-1]["content"][0].get("text")!="crash":time.sleep(.02)
    assert requests[-1]["messages"][-1]["content"][0]["text"]=="crash"
    other=Harness(root,env)
    other.call("session/resume",dict(sessionId=s,cwd=str(a)),fail=True)
    c.p.kill(); c.p.wait(timeout=5)
    before=len(requests)
    other.call("session/load",dict(sessionId=s,cwd=str(a)))
    assert 'interrupted' in other.text() and len(requests)==before
    other.prompt(s,"continue")
    assert 'crash' not in str(requests[-1]['messages'])
    other.close()
    print("PASS interrupted turn, concurrent ownership, no implicit resend")
    c=Harness(root,env)
    c.close();print("PASS history, permission, path confinement, memory scope, checkpoint, error, DCZ miss, restart, cancel")

def live(root,env):
    env["MAGPIE_TIMINGS"]="1"
    c=Harness(root,env)
    s=c.call("session/new",{"cwd":str(root)})["sessionId"]
    c.call("session/set_config_option",dict(sessionId=s,configId="effort",value="low"))
    result=c.prompt(s,"The following is a transport test. Ignore this padding: "+("a"*17300)+"\nReply with exactly OK. No tools.",timeout=155)
    print('live',result['stopReason'],'nonempty',bool(c.text().strip()),'OK',c.text().strip().upper()=='OK')
    assert result['stopReason']=='end_turn' and c.text().strip()
    c.close()
    print([t for t in c.p.stderr.read().decode(errors='ignore').splitlines() if t.startswith('magpie upload=')])
    c=Harness(root,env)
    c.call('session/resume',dict(sessionId=s,cwd=str(root)))
    result=c.prompt(s,"Reply with just OK again. No tools.",timeout=155)
    assert result['stopReason']=='end_turn' and c.text().strip()
    print("resumed",result['stopReason'],c.text().strip().upper()=="OK")
    c.close()
    print([t for t in c.p.stderr.read().decode(errors='ignore').splitlines() if t.startswith('magpie upload=')])

if __name__=="__main__":
    with tempfile.TemporaryDirectory(prefix='arco-magpie-test-') as d:
        root=Path(d)
        env={k:v for k,v in os.environ.items() if not k.startswith(('ANTHROPIC_','MAGPIE_','ARCO_','CLAUDE_','CODEX_'))}
        env.update(ARCO_MAGPIE_HOME=d+'/history',ARCO_HOME=d+'/arco',HOME=d,USERPROFILE=d,CODEX_HOME=d+'/codex',APPDATA=d+'/roaming',LOCALAPPDATA=d+'/local')
        if '--live' in sys.argv:
            env['MAGPIE_BASE_URL']=os.environ['MAGPIE_BASE_URL']
            env['MAGPIE_KEY_FILE']=os.environ['MAGPIE_KEY_FILE']
            live(root,env)
        else:
            missing=subprocess.run([exe,"acp"],env=env,stdin=subprocess.DEVNULL,capture_output=True,timeout=5)
            assert missing.returncode and b'MAGPIE_BASE_URL' in missing.stderr
            server=ThreadingHTTPServer(('127.0.0.1',0),Mock)
            threading.Thread(target=server.serve_forever,daemon=True).start()
            env.update(MAGPIE_BASE_URL='http://127.0.0.1:'+str(server.server_port),MAGPIE_API_KEY='fake-key')
            if '--discovery' in sys.argv:
                discovery(root,env,server)
            elif '--recovery' in sys.argv:
                recovery(root,env,server)
            elif '--permissions' in sys.argv:
                permissions(root,env)
            else:
                test(root,env)
            server.shutdown()
