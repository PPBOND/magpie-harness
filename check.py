"""Black-box checks for the actual Windows binary. No real profiles, network or key by default."""
import sys, os, time, json, subprocess, tempfile, threading, queue, sqlite3, gzip, base64, struct, zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

exe=Path(os.environ.get("HARNESS_EXE", "target/release/arco-magpie.exe")).resolve()
requests=[]
encodings=[]
def png_chunk(kind,data):
    return struct.pack('>I',len(data))+kind+data+struct.pack('>I',zlib.crc32(kind+data))
PNG=base64.b64encode(b'\x89PNG\r\n\x1a\n'+png_chunk(b'IHDR',struct.pack('>IIBBBBB',1,1,8,2,0,0,0))
                     +png_chunk(b'IDAT',zlib.compress(b'\0\xff\0\0'))+png_chunk(b'IEND',b'')).decode('ascii')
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
        if getattr(self.server,"capture",False):
            self.server.attribution.append((self.headers.get("User-Agent"),self.headers.get("X-Magpie-Agent")))
        assert self.headers.get("authorization")=="Bearer fake-key"
        raw=self.rfile.read(int(self.headers["Content-Length"]))
        enc=self.headers.get("content-encoding")
        encodings.append(enc)
        if getattr(self.server,"reject_upload",None):
            status=self.server.reject_upload
            if status=="disconnect":return
            self.send_response(status)
            if status==408:self.send_header("x-magpie-dictionary-miss","1")
            self.end_headers()
            return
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
        if self.headers.get("X-Magpie-Keep-Body") and not getattr(self.server,"skip_ack",False):
            import base64,hashlib
            self.send_header('x-magpie-kept-body',':'+base64.b64encode(hashlib.sha256(raw).digest()).decode()+':')
        self.end_headers()
        def e(event,**k):
            self.wfile.write(("event: "+event+"\ndata: "+json.dumps(dict(type=event,**k))+"\n\n").encode())
            self.wfile.flush()
        usage={"input_tokens":600}
        if q=="project one": usage["output_tokens"]=1
        e("message_start",message={"usage":usage})
        if getattr(self.server,'fragment_at',None)==len(requests):
            e("content_block_start",index=0,content_block={"type":"text","text":"visible "})
            e("content_block_delta",index=0,delta={"type":"text_delta","text":"fragment"})
            self.server.end_fragment.wait(10)
            return
        if q == getattr(self.server, 'pause_prompt', None):
            self.server.started.set()
            assert self.server.release.wait(10)
            if getattr(self.server, 'cancel_held_prompt', False):
                return
        if q=="crash":
            time.sleep(4)
            return
        if q=="delay":time.sleep(5);return
        if q=="partial":return
        if getattr(self.server,"read_batches",0):
            block=dict(type="tool_use",id=f"read-{self.server.read_batches}",
                       name="read_file",input=dict(path="proof.txt"))
            self.server.read_batches-=1
            e("content_block_start",index=0,content_block=block)
            reason="tool_use"
        elif q=="multi stage" or (isinstance(last,list) and last[0].get("tool_use_id")=="first-read"):
            writing=q!="multi stage"
            block=dict(type="tool_use",id="second-edit" if writing else "first-read",
                name="edit_file" if writing else "read_file",
                input=dict(path="untouched.txt",old_text="",new_text="bad") if writing else dict(path="proof.txt"))
            e("content_block_start",index=0,content_block=block)
            reason="tool_use"
        elif q=="four png results":
            e("content_block_start",index=0,content_block=dict(type="thinking",thinking="look",signature="signed-A"))
            e("content_block_stop",index=0)
            for i in range(4):
                e("content_block_start",index=i+1,content_block=dict(type="tool_use",id=f"png-{i}",
                    name="read_file",input=dict(path=f"image{i}.png")))
                e("content_block_stop",index=i+1)
            e("message_delta",delta={"stop_reason":"tool_use"},usage={"output_tokens":5})
            e("message_stop")
            return
        elif q=="large results":
            for i in range(2):
                e('content_block_start',index=i,content_block={"type":"tool_use","id":"read"+str(i),"name":"read_file","input":{"path":f"part{i}.txt"}})
                e('content_block_stop',index=i)
            e('message_delta',delta={"stop_reason":"tool_use"},usage={"output_tokens":5})
            e('message_stop')
            return
        elif "tools" not in req and getattr(self.server,"fail_summary",False):
            self.server.fail_summary-=1
            if self.server.fail_summary==0:return
            e("content_block_start",index=0,content_block={"type":"text","text":"checkpoint"})
            reason="end_turn"
        elif q=="overlap":
            e("content_block_start",index=0,content_block=dict(type="tool_use",id="replace",name="edit_file",
                input=dict(path="overlap.txt",old_text="aa",new_text="x")))
            reason="tool_use"
        elif q=="crlf":
            e('content_block_start',index=0,content_block={"type":"tool_use","id":"crlf","name":"edit_file","input":{}})
            args=json.dumps(dict(path="lines.txt",old_text="one\ntwo",new_text="a\nb"))
            e('content_block_delta',index=0,delta={"type":"input_json_delta","partial_json":args})
            reason="tool_use"
        elif q.startswith("builtin:"):
            tool=json.loads(q[len("builtin:"):])
            e('content_block_start',index=0,content_block=dict(type='tool_use',id='builtin',**tool))
            reason='tool_use'
        elif q.startswith("ps:"):
            input=json.loads(q[3:])
            e('content_block_start',index=0,content_block=dict(type='tool_use',id='ps',name='powershell',input=input))
            reason='tool_use'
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
                if r['params']['toolCall']['title'].startswith('Computer Use'):
                    assert [o['kind'] for o in r['params']['options']]==['allow_once','reject_once']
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

def steering(root,env,server):
    c=Harness(root,env)
    try:
        caps=c.call('initialize',dict(protocolVersion=1,clientCapabilities={}))['agentCapabilities']
        assert caps['promptCapabilities']['midTurnInput'] is True
        sid=c.call('session/new',dict(cwd=str(root)))['sessionId']
        def send(i,txt,picture=False):
            blocks=[dict(type='text',text=txt)]
            if picture:
                blocks.append(dict(type='image',mimeType='image/png',data=PNG))
            c.send(dict(id=i,method='session/prompt',params=dict(sessionId=sid,prompt=blocks)))
        def replies(*ids):
            seen={}
            while len(seen)<len(ids):
                r=c.out.get(timeout=10)
                if r.get('method')=='session/update':
                    continue
                assert r['id'] in ids and r['id'] not in seen and 'result' in r, r
                seen[r['id']]=r['result']
            return seen
        def pause(q):
            server.started=threading.Event()
            server.release=threading.Event()
            server.pause_prompt=q
            send(900,q)
            assert server.started.wait(8)
        for q in ('ordinary text','create'):
            before=len(requests)
            pause(q)
            send(901,'first correction',True)
            send(902,'second correction')
            # A barrier on the same ACP input stream, not a timing assumption.
            c.call('session/options',{})
            server.release.set()
            assert all(r['stopReason']=='end_turn' for r in replies(900,901,902).values())
            assert len(requests)==before+2
            original,continued=requests[-2:]
            assert continued['messages'][:-2]==original['messages']
            last=continued['messages'][-1]
            assert last['role']=='user'
            blocks=last['content']
            assert [b.get('text') for b in blocks[-3:]]==['first correction',None,'second correction']
            assert blocks[-2]['source']['data']==PNG
            if q=='create':
                assert blocks[0]['type']=='tool_result' and blocks[0]['is_error']
                assert 'Skipped' in blocks[0]['content'] and not (root/'create.txt').exists()
        c.call('session/load',dict(sessionId=sid,cwd=str(root)))
        assert 'correction' not in c.text()
        replay=[e['content'] for e in c.events if e['sessionUpdate']=='user_message_chunk']
        assert [b.get('text') for b in replay]==['ordinary text','first correction',None,'second correction',
                                                 'create','first correction',None,'second correction']
        assert all(b['data']==PNG for b in replay if b['type']=='image')
        pause('delay')
        send(901,'never submitted')
        c.send(dict(method='session/cancel',params=dict(sessionId=sid)))
        stopped=replies(900,901)
        assert stopped[900]['stopReason']=='cancelled'
        assert stopped[901]['_meta']['arco.dev/unread'] is True
        server.release.set()
        assert c.prompt(sid,'continue')['stopReason']=='end_turn'
        assert 'never submitted' not in str(requests[-1])
        # Interrupt both the initial stream and a continuation after a tool batch.
        for step,initial in enumerate(('cancel before tools','tool:read_file:missing.txt'),1):
            server.fragment_at=len(requests)+step
            server.end_fragment=threading.Event()
            send(900,initial)
            visible=''
            while visible!='visible fragment':
                event=c.out.get(timeout=10)
                event=event['params']['update']
                if event['sessionUpdate']=='agent_message_chunk':
                    visible+=event['content']['text']
            c.send(dict(method='session/cancel',params=dict(sessionId=sid)))
            assert replies(900)[900]['stopReason']=='cancelled'
            server.end_fragment.set()
            # No in-memory timeline can supply the fragment after a process restart.
            c.close()
            c=Harness(root,env)
            for _ in range(2):
                c.call('session/load',dict(sessionId=sid,cwd=str(root)))
                assert c.text().count(visible)==step
                chunks=[e for e in c.events if e['sessionUpdate']=='agent_message_chunk']
                assert chunks[-2]['content']['text']==visible
                assert chunks[-1]['_meta']['arco.dev/stopReason']=='cancelled'
                assert '[cancelled]' in chunks[-1]['content']['text']
            assert len(requests)==server.fragment_at
            c.prompt(sid,'after interrupt')
            assert 'visible fragment' not in str(requests[-1]) and 'ordinary text' in str(requests[-1])
            if step==2:
                assert any(b['type']=='tool_result' for msg in requests[-1]['messages']
                           for b in msg['content'])
        before=len(requests)
        c.prompt(sid,'/compact')
        assert len(requests)>before and 'visible fragment' not in str(requests[before:])
        c.call('session/load',dict(sessionId=sid,cwd=str(root)))
        assert c.text().count('visible fragment')==2
        pause('local command barrier')
        send(901,'/remember only-local')
        c.call('session/options',{})
        server.release.set()
        assert all(r['stopReason']=='end_turn' for r in replies(900,901).values())
        assert '/remember' not in str(requests[-1])
        c.prompt(sid,'/memory')
        assert 'only-local' in c.text()
        print('PASS same-turn text, image, tool admission, replay, Stop, unread input and local commands')
        (root/'proof.txt').write_text('proof')
        server.read_batches=25
        before=len(requests)
        assert c.prompt(sid,'long turn')['stopReason']=='end_turn'
        assert c.text()=='pong' and len(requests)==before+26
        results=[req['messages'][-1]['content'][0] for req in requests[before+1:]]
        assert [b['tool_use_id'] for b in results]==[f'read-{i}' for i in range(25,0,-1)]
        assert all(not b.get('is_error') and 'proof' in b['content'] for b in results)
        print('PASS 25 tool batches and final answer in one prompt')
    finally:
        if hasattr(server,'release'): server.release.set()
        c.close()

def editing_and_side_questions(root,env,server):
    opus='claude/claude-opus-5-6'
    other='claude/claude-sonnet-5-6'
    server.models=[dict(id=m, reasoning_levels=['low','high']) for m in [opus,other]]
    c=Harness(root,env)
    try:
        caps=c.call('initialize',dict(protocolVersion=1,clientCapabilities={}))['agentCapabilities']
        assert 'fork' in caps['sessionCapabilities']
        sid=c.call('session/new',dict(cwd=str(root)))['sessionId']
        project=dict(sessionId=sid,cwd=str(root))
        available=c.call('session/options',{})['_meta']['arco.dev/modelEfforts']
        assert [c['value'] for c in available[other]['options']]==['low','high']
        def send(i,text,turn,user):
            p=dict(sessionId=sid,prompt=[dict(type='text',text=text)])
            p['_meta']={'arco.dev/history':dict(turnId=turn,userId=user)}
            c.send(dict(id=i,method='session/prompt',params=p))
        def received(i):
            while True:
                r=c.out.get(timeout=12)
                if r.get('method')=='session/update': continue
                assert r['id']==i and 'result' in r,r
                return r['result']
        def prompt(i,text):
            send(i,text,f'turn-{i}',f'message-{i}')
            assert received(i)['stopReason']=='end_turn'
        def write(i,name,body):
            prompt(i,'builtin:'+json.dumps(dict(name='write_file',input=dict(path=name,content=body))))
        def setting(option,value):
            return c.call('session/set_config_option',dict(sessionId=sid,configId=option,value=value))
        setting('mode','accept-edits')
        original=root/'previous.txt'
        original.write_bytes(b'original\r\n')
        prompt(910,'base history')
        write(911,'previous.txt','first\r\n')
        write(912,'previous.txt','second\r\n')
        write(913,'created.txt','created')
        c.call('session/load',project)
        assert 'created' in str(c.events)
        turns=[e.get('_meta',{}).get('arco.dev/history',{}).get('turnId') for e in c.events]
        assert [x for x in turns if x]==['turn-910','turn-911','turn-912','turn-913']
        preview=lambda dry: c.call('_magpie/session/rewindFiles',dict(sessionId=sid,userMessageId='message-911',dryRun=dry))
        r=preview(True)
        assert r['canRewind'] and set(r['filesChanged'])=={'previous.txt','created.txt'},r
        assert (root/'created.txt').is_file() and original.read_bytes()==b'second\r\n'
        original.write_bytes(b'user made a new edit')
        assert not preview(False)['canRewind'] and (root/'created.txt').is_file()
        original.write_bytes(b'second\r\n')
        hardlink=root/'second-name.txt'
        os.link(original,hardlink)
        assert not preview(True)['canRewind']
        assert (root/'created.txt').is_file()
        hardlink.unlink()
        stage=c.call('_magpie/session/rewindFiles',dict(**project,userMessageId='message-911',stage=True))
        assert stage['canRewind'] and original.read_bytes()==b'original\r\n'
        assert not (root/'created.txt').exists()
        c.call('_magpie/session/unstage',project)
        assert original.read_bytes()==b'second\r\n' and (root/'created.txt').is_file()
        assert preview(False)['canRewind']
        assert original.read_bytes()==b'original\r\n' and not (root/'created.txt').exists()
        assert not preview(False)['canRewind']
        new=c.call('session/fork',dict(**project,turnId='turn-911',mcpServers=[]))['sessionId']
        latest=c.call('session/fork',dict(**project,mcpServers=[]))['sessionId']
        for child,last in [(new,'turn-911'),(latest,'turn-913')]:
            c.call('session/load',dict(sessionId=child,cwd=str(root)))
            replayed=[e['_meta']['arco.dev/history']['turnId'] for e in c.events
                      if 'turnId' in e.get('_meta',{}).get('arco.dev/history',{})]
            assert replayed[-1]==last and child!=sid
        rollback=lambda last,fail: c.call('_magpie/session/rollback',dict(**project,
            beforeTurnId='turn-912',lastSeenUserMessageId=last),fail=fail)
        rollback('message-912',True)
        rollback('message-913',False)
        c.call('session/load',project)
        assert 'turn-911' in str(c.events) and 'turn-912' not in str(c.events)
        assert original.read_bytes()==b'original\r\n'
        assert c.prompt(latest,'the copy still has later history')['stopReason']=='end_turn'
        assert 'created.txt' in str(requests[-1])
        assert c.prompt(sid,'the source has earlier history')['stopReason']=='end_turn'
        assert 'created.txt' not in str(requests[-1])
        limits=c.call('_magpie/account/limits',{})
        assert len(limits)==2 and 'private-account' not in str(limits)
        report=c.call('_magpie/session/context',project)
        assert report['used']>0 and sum(c['tokens'] for c in report['categories'])==report['size']
        assert any('estimated' in c['name'] for c in report['categories'])

        # The main turn stays in flight while an independent side request runs.
        server.pause_prompt='change model'
        server.started=threading.Event()
        server.release=threading.Event()
        send(920,'change model','turn-920','message-920')
        assert server.started.wait(8)
        first=requests[-1]
        changed=setting('model',other)
        assert any(o['id']=='model' and o['currentValue']==other for o in changed['configOptions'])
        setting('effort','high')
        side=c.call('_magpie/session/sideQuestion',dict(sessionId=sid,requestId='side',question='What did we already do?'))
        assert side['answer']=='checkpoint'
        side_request=requests[-1]
        assert side_request['model']==other and 'tools' not in side_request
        assert 'base history' in str(side_request) and 'What did we already do?' in str(side_request)
        assert first['model']==opus
        send(921,'correction without stopping','turn-920','message-921')
        c.call('session/options',{})
        server.release.set()
        replied=set()
        while len(replied)<2:
            r=c.out.get(timeout=10)
            if r.get('method')=='session/update':continue
            assert r['result']['stopReason']=='end_turn'
            replied.add(r['id'])
        assert replied=={920,921}
        assert requests[-1]['model']==other and requests[-1]['output_config']['effort']=='high'
        assert 'correction without stopping' in str(requests[-1])
        assert 'What did we already do?' not in str(requests[-1])
        result=c.call('session/load',project)
        assert any(o['id']=='effort' and o['currentValue']=='high' for o in result['configOptions'])
        assert 'What did we already do?' not in str(c.events) and 'message-921' in str(c.events)
        c.call('_magpie/session/rollback',dict(**project,beforeTurnId='turn-910',lastSeenUserMessageId='message-921'))
        c.call('session/load',project)
        assert not any(e['sessionUpdate'] in ('user_message_chunk','agent_message_chunk') for e in c.events)
        c.call('session/close',dict(sessionId=sid))
        c.call('session/resume',project)
        assert c.prompt(sid,'resume the empty conversation')['stopReason']=='end_turn'
        guide=dict(sessionId=sid,prompt=[dict(type='text',text='explicit control guidance')])
        assert c.call('_session/steering',guide)['outcome']=='promptRequired'
        for cancelled in [False,True]:
            server.pause_prompt='control steering'
            server.cancel_held_prompt=cancelled
            server.started=threading.Event()
            server.release=threading.Event()
            send(930,'control steering',f'control-{cancelled}',f'control-user-{cancelled}')
            assert server.started.wait(8)
            c.send(dict(id=931,method='_session/steering',params=guide))
            c.call('session/options',{})
            if cancelled:
                c.send(dict(method='session/cancel',params=dict(sessionId=sid)))
            else:
                server.release.set()
            replies={}
            while len(replies)<2:
                r=c.out.get(timeout=10)
                if r.get('method')=='session/update':continue
                replies[r['id']]=r['result']
            assert replies[931]['outcome']==('promptRequired' if cancelled else 'injected')
            assert replies[930]['stopReason']==('cancelled' if cancelled else 'end_turn')
            server.release.set()
        work=root/'primary';work.mkdir()
        extra=root/'additional';extra.mkdir()
        (extra/'proof.txt').write_text('granted content')
        opt=dict(cwd=str(work),additionalDirectories=[str(extra)])
        scope=c.call('session/new',opt)['sessionId']
        c.prompt(scope,'builtin:'+json.dumps(dict(name='read_file',input=dict(path=str(extra/'proof.txt')))))
        assert 'granted content' in str(requests[-1])
        c.call('session/resume',dict(sessionId=scope,cwd=str(work)))
        c.prompt(scope,'builtin:'+json.dumps(dict(name='read_file',input=dict(path=str(extra/'proof.txt')))))
        assert requests[-1]['messages'][-1]['content'][0]['is_error']
        print('PASS whole and checkpoint fork, guarded rollback, staged file restore, live inference, isolated side question, scoped directories, context and quotas')
    finally:
        if hasattr(server,'release'):server.release.set()
        c.close()

def cache_prefix(root,env,server):
    server.capture=True
    server.attribution=[]
    c=Harness(root,env)
    sid=c.call("session/new",dict(cwd=str(root)))["sessionId"]
    try:
        c.prompt(sid,'first')
        assert encodings==[None]
        c.prompt(sid,'tool:list_files:.')
        assert len(requests)==3
        c.prompt(sid,'body grows '+('x'*18000))
        assert encodings[-1]=='gzip'
        c.prompt(sid,'follow up')
        assert encodings[-2:]==['dcz','gzip']
        c.close()
        c=Harness(root,env)
        c.call('session/resume',dict(sessionId=sid,cwd=str(root)))
        c.prompt(sid,'resumed')
        assert encodings[-2:]==['dcz','gzip']
        for earlier,later in zip(requests,requests[1:]):
            assert earlier['messages']==later['messages'][:len(earlier['messages'])]
            assert {k:v for k,v in earlier.items() if k!='messages'}=={k:v for k,v in later.items() if k!='messages'}
        assert len(server.attribution)==len(encodings)
        assert set(server.attribution)=={('magpie/arco-harness','arco-magpie')},server.attribution
        print('PASS stable model prefix and attribution through tool use, identity, gzip, DCZ miss and restart')
    finally:c.close()

def dcz_resume(root,env,server):
    images=[]
    small=base64.b64decode(PNG)
    for i in range(4):
        data=small[:-12]+png_chunk(b'tEXt',b'note\0'+bytes([65+i])*8192)+small[-12:]
        (root/f'image{i}.png').write_bytes(data)
        images.append(base64.b64encode(data).decode())
    c=Harness(root,env)
    sid=c.call("session/new",dict(cwd=str(root)))["sessionId"]
    db=sqlite3.connect(Path(env['ARCO_MAGPIE_HOME'])/'history.sqlite3')
    def hint():
        return db.execute("SELECT bytes,sha FROM hints WHERE sid=?",(sid,)).fetchone()
    try:
        c.prompt(sid,'four png results')
        messages=requests[-1]['messages']
        calls,results=[m['content'] for m in messages[-2:]]
        assert calls[0]['signature']=='signed-A'
        assert [b['id'] for b in calls[1:]]==[b['tool_use_id'] for b in results]==[f'png-{i}' for i in range(4)]
        assert [b['content'][0]['source']['data'] for b in results]==images
        n,sha=hint()
        c.close()
        c=Harness(root,env)
        server.skip_ack=True
        for age,reject,expected in [
            (10800,'disconnect',['dcz']), (10800,408,['dcz']), (10800,400,['dcz']),
            (86340,None,['dcz','gzip']), (86400,None,['gzip']), (-60,None,['gzip']),
            (10800,None,['dcz','gzip'])
        ]:
            with db:
                db.execute("INSERT OR REPLACE INTO hints VALUES(?,?,?,unixepoch()-?)",(sid,n,sha,age))
            c.call('session/resume',dict(sessionId=sid,cwd=str(root)))
            server.reject_upload=reject
            start=len(encodings)
            c.prompt(sid,"continue",fail=bool(reject))
            assert encodings[start:]==expected,(age,reject,encodings[start:])
            if reject:
                assert hint()==(n,sha)
            else:
                assert requests[-1]['messages'][:len(messages)]==messages
                if expected[0]=='dcz':assert hint() is None
            c.call('session/close',dict(sessionId=sid))
        with db:
            db.execute("INSERT OR REPLACE INTO hints VALUES(?,?,?,unixepoch())",(sid,n,bytes(32)))
        c.call('session/resume',dict(sessionId=sid,cwd=str(root)))
        start=len(encodings)
        c.prompt(sid,'changed digest')
        assert encodings[start:]==['gzip'] and hint() is None
        print('PASS signed PNG history, 3h/24h, stale hints, explicit miss and ambiguous failures')
    finally:
        db.close()
        c.close()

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

def continuity(root,env,server):
    env=dict(env,MAGPIE_CONTEXT_WINDOW="16384")
    db_path=Path(env['ARCO_MAGPIE_HOME'])/'history.sqlite3'
    for i in range(2):
        (root/f"part{i}.txt").write_text(f"HEAD{i}"+'中'*9800+f"TAIL{i}",encoding='utf8')
    c=Harness(root,env)
    try:
        s=c.call('session/new',dict(cwd=str(root)))['sessionId']
        err=c.prompt(s,'large results',fail=True)
        assert '/compact' in err['message'] and len(requests)==1
        server.fail_summary=2
        c.prompt(s,'/compact',fail=True)
        first_piece=requests[-2]['messages'][0]['content']
        assert any(e['sessionUpdate']=='agent_thought_chunk' for e in c.events)
        db=sqlite3.connect(db_path)
        try:
            assert db.execute('select count(*) from checkpoints').fetchone()==(0,)
            assert db.execute('select count(*) from summary_drafts').fetchone()==(1,)
            def transcript():
                return db.execute("select answer from turns where sid=? and state='partial'",(s,)).fetchone()[0]
            original=transcript()
            pair=json.loads(original)
            assert [x['id'] for x in pair[0]['content']]==[x['tool_use_id'] for x in pair[1]['content']]==['read0','read1']
            c.close()
            c=Harness(root,env)
            c.call('session/resume',dict(cwd=str(root),sessionId=s))
            first=len(requests)
            c.prompt(s,'/compact')
            assert 'Checkpoint saved' in c.text() and transcript()==original
            pieces=[r['messages'][0]['content'] for r in requests[first:]]
            assert first_piece not in pieces and first_piece.count('中')>0
            assert len(pieces)>0 and sum(p.count('中') for p in [first_piece]+pieces)==19600
            assert db.execute('select count(*) from checkpoints').fetchone()==(1,)
            assert db.execute('select count(*) from summary_drafts').fetchone()==(0,)
            c.prompt(s,'next')
            assert 'checkpoint' in requests[-1]['system'] and len(requests[-1]['messages'])==1
        finally:db.close()
        image_sid=c.call('session/new',dict(cwd=str(root)))['sessionId']
        c.prompt(image_sid,'earlier')
        raw=base64.b64decode(PNG)
        pixels=base64.b64encode(raw[:-12]+png_chunk(b'tEXt',b'note\0'+b'A'*49152)+raw[-12:]).decode()
        c.call('session/prompt',dict(sessionId=image_sid,prompt=[dict(type='image',mimeType='image/png',data=pixels)]))
        c.prompt(image_sid,'/compact')
        c.prompt(image_sid,'after image')
        assert requests[-1]['messages'][0]['content'][0]['source']['data']==pixels
        print('PASS resumed summary and retained latest image bytes')
        s=c.call('session/new',dict(cwd=str(root)))['sessionId']
        c.prompt(s,'x'*18000)
        server.skip_ack=True
        start=len(encodings)
        c.prompt(s,'miss')
        c.prompt(s,'follow up')
        c.close()
        c=Harness(root,env)
        c.call('session/resume',dict(cwd=str(root),sessionId=s))
        c.prompt(s,'resume')
        assert encodings[start:]==['dcz','gzip','gzip','gzip'],encodings[start:]
        (root/'proof.txt').write_text("retained result",encoding="utf8")
        s=c.call('session/new',dict(cwd=str(root)))['sessionId']
        c.send(dict(id=900,method='session/prompt',params=dict(sessionId=s,prompt=[dict(type='text',text='multi stage')])))
        for _ in range(20):
            event=c.out.get(timeout=5)
            if event.get('method')=='session/request_permission': break
        else:raise AssertionError('approval missing')
        c.p.kill()
        c.p.wait(timeout=5)
        c=Harness(root,env)
        before=len(requests)
        c.call('session/resume',dict(cwd=str(root),sessionId=s))
        assert len(requests)==before and not (root/'untouched.txt').exists()
        c.prompt(s,'continue')
        history=requests[-1]['messages']
        assert [history[i]['content'][0]['tool_use_id'] for i in (2,4)]==['first-read','second-edit']
        assert 'retained result' in history[2]['content'][0]['content']
        assert history[4]['content'][0]['is_error'] and not c.asks
        assert not (root/'untouched.txt').exists()
        print("PASS crash during second batch approval, no tool replay")
        print("PASS oversize recovery, failed checkpoint atomicity, paired tools, stale hint after restart")
    finally: c.close()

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
    tool("edit_file","granted.txt",True,1,"always")
    tool("edit_file","also-granted.txt",True)
    assert mode(choose("accept-edits"))=="accept-edits"
    tool("edit_file","accepted.txt",True)
    tool("edit_file","../still-outside.txt",False)
    assert mode(choose("read-only"))=="read-only"
    tool("list_files",".",True)
    tool("edit_file","no.txt",False,allow=True)
    assert not (workspace/'no.txt').exists() and not (workspace/'denied.txt').exists()
    assert all(t["name"] not in ("edit_file","powershell") for t in requests[-1]["tools"])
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
    overlap=workspace/'overlap.txt'
    overlap.write_text('aaa')
    c.prompt(sid,'overlap',allow=True)
    assert overlap.read_text()=='aaa' and requests[-1]['messages'][-1]['content'][0]['is_error']
    c.send(dict(id=800,method='session/prompt',params=dict(sessionId=sid,prompt=[dict(type='text',text='tool:edit_file:late.txt')])))
    for _ in range(16):
        approval=c.out.get(timeout=5)
        if approval.get('method')=='session/request_permission':break
    else:raise AssertionError('missing request')
    c.send(dict(id=801,method='session/set_config_option',params=dict(sessionId=sid,configId='mode',value='read-only')))
    c.send(dict(id=approval['id'],result={'outcome':dict(outcome='selected',optionId='allow')}))
    responses={}; updates=[]
    while len(responses)<2:
        r=c.out.get(timeout=5)
        if r.get('method')=='session/update':updates.append(r['params']['update'])
        if r.get('id') in (800,801):responses[r['id']]=r['result']
    assert responses[800]['stopReason']=='end_turn' and mode(responses[801])=='read-only'
    assert not (workspace/'late.txt').exists()
    assert dict(requestId=approval['id'],approved=False) in [u.get('_meta',{}).get('arco.dev/permissionResolution') for u in updates]
    assert requests[-1]['messages'][-1]['content'][0]['is_error']

    choose('auto')
    c.send(dict(id=802,method='session/prompt',params=dict(sessionId=sid,prompt=[dict(type='text',text='tool:edit_file:released.txt')])))
    for _ in range(16):
        approval=c.out.get(timeout=5)
        if approval.get('method')=='session/request_permission':break
    else:raise AssertionError('missing request before switching to Full Access')
    c.send(dict(id=803,method='session/set_config_option',params=dict(sessionId=sid,configId='mode',value='full-access')))
    c.send(dict(id=approval['id'],result={'outcome':dict(outcome='selected',optionId='deny')}))
    responses={}; updates=[]
    while len(responses)<2:
        r=c.out.get(timeout=5)
        assert r.get('method')!='session/request_permission',r
        if r.get('method')=='session/update':updates.append(r['params']['update'])
        if r.get('id')==803:
            receipts=[u.get('_meta',{}).get('arco.dev/permissionResolution') for u in updates]
            assert dict(requestId=approval['id'],approved=True) in receipts, 'live mode acknowledged before retiring the old card'
        if r.get('id') in (802,803):responses[r['id']]=r['result']
    assert responses[802]['stopReason']=='end_turn' and mode(responses[803])=='full-access'
    assert (workspace/'released.txt').read_text()=='sample'
    assert [u['_meta']['arco.dev/permissionResolution'] for u in updates if 'arco.dev/permissionResolution' in u.get('_meta',{})]==[dict(requestId=approval['id'],approved=True)]
    assert not requests[-1]['messages'][-1]['content'][0]['is_error']
    for value in ('accept-edits','cancel'):
        choose('auto')
        target=workspace/(value+'.txt')
        c.send(dict(id=804,method='session/prompt',params=dict(sessionId=sid,prompt=[dict(type='text',text='tool:edit_file:'+target.name)])))
        while True:
            approval=c.out.get(timeout=5)
            if approval.get('method')=='session/request_permission':break
        if value=='cancel':
            c.send(dict(method='session/cancel',params=dict(sessionId=sid)))
        else:
            c.send(dict(id=805,method='session/set_config_option',params=dict(sessionId=sid,configId='mode',value=value)))
        c.send(dict(id=approval['id'],result={'outcome':dict(outcome='selected',optionId='always')}))
        receipts=[]; replies={}
        while 804 not in replies or (value!='cancel' and 805 not in replies):
            r=c.out.get(timeout=5)
            assert r.get('method')!='session/request_permission'
            receipt=r.get('params',{}).get('update',{}).get('_meta',{}).get('arco.dev/permissionResolution')
            if receipt:receipts.append(receipt)
            if r.get('id') in (804,805):replies[r['id']]=r['result']
        assert receipts==[dict(requestId=approval['id'],approved=value!='cancel')]
        assert replies[804]['stopReason']==('cancelled' if value=='cancel' else 'end_turn')
        if 805 in replies:assert mode(replies[805])==value
        assert target.exists()==(value!='cancel')
    tool('edit_file','no-stale-grant.txt',False,1)
    # Both modes ask for desktop input. A reply to the old card cannot answer the new one.
    invalid='builtin:'+json.dumps(dict(name='computer_use',input=dict(action='press',key='invalid-key')))
    c.send(dict(id=806,method='session/prompt',params=dict(sessionId=sid,prompt=[dict(type='text',text=invalid)])))
    cards=[]; replies={}; receipts=[]
    while len(replies)<2:
        r=c.out.get(timeout=5)
        if r.get('method')=='session/request_permission':
            cards.append(r['id'])
            if len(cards)==1:
                c.send(dict(id=807,method='session/set_config_option',params=dict(sessionId=sid,configId='mode',value='accept-edits')))
            else:
                assert len(cards)==2 and cards[0]!=cards[1]
                assert receipts==[dict(requestId=cards[0],approved=False)]
                for request,choice in zip(cards,['allow','deny']):
                    c.send(dict(id=request,result={'outcome':dict(outcome='selected',optionId=choice)}))
        if r.get('id') in (806,807):replies[r['id']]=r['result']
        receipt=r.get('params',{}).get('update',{}).get('_meta',{}).get('arco.dev/permissionResolution')
        if receipt:receipts.append(receipt)
    assert len(cards)==2 and mode(replies[807])=='accept-edits'
    assert replies[806]['stopReason']=='end_turn'
    assert 'Permission denied' in requests[-1]['messages'][-1]['content'][0]['content']
    c.close()
    print("PASS permissions, local paths, restart, live downgrade, automatic approval and stale replies")

def images(root,env):
    workspace=root/'project'; workspace.mkdir()
    (workspace/'picture.png').write_bytes(base64.b64decode(PNG))
    c=Harness(root,env)
    try:
        sid=c.call('session/new',dict(cwd=str(workspace)))['sessionId']
        c.call('session/prompt',dict(sessionId=sid,prompt=[dict(type='image',mimeType='image/png',data=PNG)]))
        assert requests[-1]['messages'][-1]['content'][0]['source']['data']==PNG
        for mime, data in [('image/jpeg',PNG),('image/png','AA==')]:
            before=len(requests)
            c.call('session/prompt',dict(sessionId=sid,prompt=[dict(type='image',mimeType=mime,data=data)]),fail=True)
            assert len(requests)==before
        c.prompt(sid,'tool:read_file:'+str(workspace/'picture.png'))
        result=requests[-1]['messages'][-1]['content'][0]
        assert not result['is_error'] and result['content'][0]['source']['data']==PNG
        def tool_images(events):
            return [entry['content']['data'] for e in events if e['sessionUpdate']=='tool_call_update'
                    for entry in e['content'] if entry['content']['type']=='image']
        assert tool_images(c.events)==[PNG]
        c.call('session/load',dict(sessionId=sid,cwd=str(workspace)))
        assert tool_images(c.events)==[PNG]
        for prefix in ('BMARK','P1 test','GIF89a text'):
            (workspace/'plain.txt').write_text(prefix,encoding='utf8')
            c.prompt(sid,'tool:read_file:plain.txt')
            result=requests[-1]['messages'][-1]['content'][0]
            assert result['content']=='1: '+prefix+'\n',result
        for offset in (8190,8191,8192):
            line='a'*(offset-6)+'文'
            (workspace/'main.txt').write_bytes(('BMARK\n'+line+'\n').encode('utf8'))
            c.prompt(sid,'tool:read_file:main.txt')
            result=requests[-1]['messages'][-1]['content'][0]
            assert result['content']=='1: BMARK\n2: '+line+'\n',offset
        bmp=b'BM'+struct.pack('<IHHI',58,0,0,54)+struct.pack('<IiiHHIIiiII',40,1,1,1,24,0,4,0,0,0,0)+b'\x00\x00\xff\x00'
        (workspace/'picture.bmp').write_bytes(bmp)
        c.prompt(sid,'tool:read_file:picture.bmp')
        converted=requests[-1]['messages'][-1]['content'][0]['content'][0]['source']
        assert converted['media_type']=='image/png' and base64.b64decode(converted['data']).startswith(b'\x89PNG\r\n\x1a\n')
        prompt='builtin:'+json.dumps(dict(name='computer_use',input=dict(action='press',key='invalid-key')))
        c.call('session/set_config_option',dict(sessionId=sid,configId='mode',value='read-only'))
        c.prompt(sid,prompt)
        assert c.asks==0 and 'Permission denied' in requests[-1]['messages'][-1]['content'][0]['content']
        assert 'computer_use' not in [t['name'] for t in requests[-1]['tools']]
        c.call('session/set_config_option',dict(sessionId=sid,configId='mode',value='auto'))
        c.prompt(sid,prompt,allow=True)
        assert c.asks==1 and 'Unsupported key name' in requests[-1]['messages'][-1]['content'][0]['content']
        c.call('session/set_config_option',dict(sessionId=sid,configId='mode',value='accept-edits'))
        c.prompt(sid,prompt,allow='always')
        assert c.asks==2 and 'Permission denied' in requests[-1]['messages'][-1]['content'][0]['content']
        c.prompt(sid,prompt,allow=False)
        assert c.asks==3 and 'Permission denied' in requests[-1]['messages'][-1]['content'][0]['content']
        c.call('session/set_config_option',dict(sessionId=sid,configId='mode',value='full-access'))
        c.prompt(sid,prompt)
        assert c.asks==3 and 'Unsupported key name' in requests[-1]['messages'][-1]['content'][0]['content']
        c.prompt(sid,'/compact')
        summary_request=json.dumps(requests[-1]['messages'])
        assert 'Image retained in local history' in summary_request and PNG not in summary_request
    finally:
        c.close()
    print('PASS attached and local images through Messages and ACP replay; desktop tools respect mode')

def powershell(root,env):
    workspace=root/'project';workspace.mkdir()
    c=Harness(root,env)
    sid=c.call('session/new',dict(cwd=str(workspace)))['sessionId']
    def mode(value):
        c.call('session/set_config_option',dict(sessionId=sid,configId='mode',value=value))
    def run(command,ok,asks=0,allow=False,**settings):
        before=c.asks
        c.prompt(sid,'ps:'+json.dumps(dict(command=command,**settings)),allow=allow)
        result=requests[-1]['messages'][-1]['content'][0]
        assert result['is_error'] != ok and c.asks-before==asks,result
        return result['content']
    try:
        assert 'Permission denied' in run('Write-Output NEVER',False,1)
        command="Write-Output 'magpie-approved'"
        assert 'magpie-approved' in run(command,True,1,'always')
        assert 'magpie-approved' in run(command,True)
        assert 'Permission denied' in run(command+'; Write-Output changed',False,1)
        mode('accept-edits')
        assert 'Permission denied' in run(command,False,1)
        mode('read-only')
        assert 'Permission denied' in run(command,False)
        mode('full-access')
        output=run("if ($env:MAGPIE_API_KEY) { throw 'secret inherited' }; Write-Output $PSVersionTable.PSEdition; Write-Output $PSVersionTable.PSVersion.Major; New-Item -Path 'ran.txt' -ItemType File",True)
        assert (workspace/'ran.txt').is_file() and '\nCore\n7\n' in output.replace('\r\n','\n'),output
        assert 'exit code: 7' in run('exit 7',False)
        assert '[output truncated]' in run("Write-Output ('a' * 19000)",True)
        assert 'timed out' in run('Start-Sleep -Seconds 5',False,timeout=1)
        import base64
        script="Set-Content child-started.txt ok; Start-Sleep -Seconds 4; Set-Content child-survived.txt bad"
        encoded=base64.b64encode(script.encode('utf-16le')).decode('ascii')
        launch=f"$null=Start-Process (Join-Path $PSHOME 'pwsh.exe') -WindowStyle Hidden -ArgumentList '-NoProfile','-EncodedCommand','{encoded}'; Start-Sleep -Seconds 20"
        c.send(dict(id=900,method='session/prompt',params=dict(sessionId=sid,prompt=[dict(type='text',text='ps:'+json.dumps(dict(command=launch)))])))
        deadline=time.monotonic()+8
        while time.monotonic()<deadline and not (workspace/'child-started.txt').exists():time.sleep(.05)
        assert (workspace/'child-started.txt').exists()
        c.send(dict(method='session/cancel',params=dict(sessionId=sid)))
        while True:
            response=c.out.get(timeout=6)
            if response.get('id')==900:break
        assert response['result']['stopReason']=='cancelled'
        time.sleep(4.2)
        assert not (workspace/'child-survived.txt').exists()
    finally:
        c.close()
    print('PASS PowerShell permissions, same-command grant, runtime, cwd, exit code, output bound, timeout and descendant cancellation')

def file_tools(root,env):
    workspace=root/'project'; workspace.mkdir()
    src=workspace/'src'; src.mkdir()
    (workspace/'.gitignore').write_text('ignored.txt\n',encoding='utf-8')
    (src/'ignored.txt').write_text('NEEDLE ignored',encoding='utf-8')
    (src/'a.txt').write_text('before\nNEEDLE 12\nafter\n',encoding='utf-8')
    (src/'a.rs').write_text('NEEDLE other extension',encoding='utf-8')
    (src/'.env.test').write_text('NEEDLE protected name',encoding='utf-8')
    credential=src/'custom-token.txt'; credential.write_text('fake-key',encoding='utf-8')
    (src/'alias.txt').hardlink_to(credential)
    env['MAGPIE_KEY_FILE']=str(credential)
    outside=root/'outside'; outside.mkdir()
    (outside/'outside.txt').write_text('NEEDLE outside',encoding='utf-8')
    try:
        (src/'linked').symlink_to(outside,target_is_directory=True)
    except OSError:
        if os.name!='nt': raise
        junction_env=dict(os.environ,TEST_LINK=str(src/'linked'),TEST_TARGET=str(outside))
        subprocess.run(['pwsh.exe','-NoProfile','-NonInteractive','-Command',
                        'New-Item -ItemType Junction -Path $env:TEST_LINK -Target $env:TEST_TARGET -ErrorAction Stop | Out-Null'],
                       env=junction_env,check=True,timeout=10)
    c=Harness(root,env)
    sid=c.call('session/new',dict(cwd=str(workspace)))['sessionId']
    def mode(value):
        c.call('session/set_config_option',dict(sessionId=sid,configId='mode',value=value))
    def use(name,input,ok=True,asks=0,allow=False):
        before=c.asks
        c.prompt(sid,'builtin:'+json.dumps(dict(name=name,input=input)),allow=allow)
        result=requests[-1]['messages'][-1]['content'][0]
        assert result['is_error'] != ok and c.asks-before==asks,(name,result,c.asks-before)
        return result['content']
    try:
        use('read_file',dict(path='src/alias.txt'),ok=False)
        listing=use('list_files',dict(path='src')).splitlines()
        assert 'a.txt' in listing and not {'alias.txt','custom-token.txt','linked','.env.test'}.intersection(listing),listing
        found=use('find',dict(pattern='*.txt'))
        assert found.strip()=='src/a.txt',found
        assert use('find',dict(pattern='src/**/*.txt',limit=1)).startswith('src/a.txt\n[Result limit'),found
        hits=use('grep',dict(pattern='needle',literal=True,ignoreCase=True,glob='src/**/*.txt',context=1))
        assert hits.splitlines()==['src/a.txt-1- before','src/a.txt:2: NEEDLE 12','src/a.txt-3- after'],hits
        assert use('grep',dict(pattern='fake-key'))=='No matches.'
        assert 'a.txt:2: NEEDLE 12' in use('grep',dict(path='src/a.txt',pattern=r'NEEDLE\s+\d+'))
        assert 'Outside workspace' in use('grep',dict(path='../outside',pattern='NEEDLE'),ok=False)
        assert use('read_file',dict(path='src/a.txt',start=2,limit=1)).startswith('2: NEEDLE 12\n[truncated')

        target=workspace/'new'/'deep'/'file.txt'
        scope=str(target.relative_to(workspace))
        use('write_file',dict(path=scope,content='alpha\r\nbeta\r\n'),ok=False,asks=1)
        assert not target.parent.exists()
        use('write_file',dict(path=scope,content='alpha\r\nbeta\r\n'),asks=1,allow='always')
        assert target.read_bytes()==b'alpha\r\nbeta\r\n'
        use('edit_file',dict(path=scope,edits=[dict(old_text='beta',new_text='second'),dict(old_text='alpha',new_text='first')]))
        assert target.read_bytes()==b'first\r\nsecond\r\n'
        overlap=use('edit_file',dict(path=scope,edits=[dict(old_text='first',new_text='x'),dict(old_text='first\nsecond',new_text='y')]),ok=False)
        assert 'overlap' in overlap and target.read_bytes()==b'first\r\nsecond\r\n'
        use('write_file',dict(path=scope,content='complete\n'))
        assert target.read_bytes()==b'complete\n'
        use('write_file',dict(path='src/.env.test',content='blocked'),ok=False)
        assert (src/'.env.test').read_text(encoding='utf-8')=='NEEDLE protected name'

        mode('read-only')
        assert use('find',dict(pattern='*.rs')).strip()=='src/a.rs'
        use('write_file',dict(path=scope,content='blocked'),ok=False)
        assert target.read_bytes()==b'complete\n'
        mode('accept-edits')
        use('write_file',dict(path='src/alias.txt',content='blocked'),ok=False)
        use('edit_file',dict(path='src/alias.txt',old_text='fake-key',new_text='blocked'),ok=False)
        use('write_file',dict(path='src/linked/blocked.txt',content='blocked'),ok=False)
        use('write_file',dict(path='bad/nul.txt',content='blocked'),ok=False)
        use('write_file',dict(path='bad/test.txt',content='a\0b'),ok=False)
        assert not (workspace/'bad').exists() and not (outside/'blocked.txt').exists()
        assert (src/'alias.txt').samefile(credential) and credential.read_text()=='fake-key'
        use('write_file',dict(path=scope,content='accepted'))
        assert target.read_bytes()==b'accepted'
        mode('full-access')
        assert 'outside.txt:1: NEEDLE outside' in use('grep',dict(path=str(outside),pattern='NEEDLE'))
        use('write_file',dict(path=str(credential),content='blocked'),ok=False)
    finally:
        c.close()
    print('PASS find and grep path and ignore rules, write approvals, read-only, full access and batch edits')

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
    sample=next(e["_meta"]["arco.dev/outputSpeed"] for e in c.events if e["sessionUpdate"]=="usage_update")
    assert sample["tokens"]==2 and sample["basis"]=="counterWindow" and sample["elapsedMicros"]>0
    c.call("session/prompt",dict(sessionId=s,prompt=[{"type":"text","text":"中文历史测试"},{"type":"image","mimeType":"image/png","data":PNG}]))
    assert requests[-1]["messages"][-1]["content"][1]["source"]["media_type"]=="image/png"
    c.prompt(s,"/history 中文历史");assert "No matches" not in c.text()
    x=new(b);c.prompt(x,"project two")
    assert "Cargo" not in json.dumps(requests[-1])
    sample=next(e["_meta"]["arco.dev/outputSpeed"] for e in c.events if e["sessionUpdate"]=="usage_update")
    assert sample["tokens"]==3 and sample["basis"]=="turnAverage" and sample["elapsedMicros"]>0
    c.call("session/load",dict(sessionId=s,cwd=str(b)),fail=True)
    c.call("session/set_config_option",dict(sessionId=s,configId="effort",value="max"))
    c.prompt(s,"deny")
    assert not (a/'deny.txt').exists() and requests[-1]["messages"][-1]["content"][0]['is_error']
    c.prompt(s,"escape",allow=True);assert not (root/'outside.txt').exists()
    c.prompt(s,"create",allow=True);assert (a/'create.txt').read_text()=="abc"
    c.prompt(s,"edit",allow=True);assert (a/'create.txt').read_text()=="done"
    c.prompt(s,"partial",fail=True)
    assert not any("arco.dev/outputSpeed" in e.get("_meta",{}) for e in c.events)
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
            if '--history-edit' in sys.argv:
                editing_and_side_questions(root,env,server)
            elif '--steering' in sys.argv:
                steering(root,env,server)
            elif '--cache-prefix' in sys.argv:
                cache_prefix(root,env,server)
            elif '--dcz-resume' in sys.argv:
                dcz_resume(root,env,server)
            elif '--continuity' in sys.argv:
                continuity(root,env,server)
            elif '--discovery' in sys.argv:
                discovery(root,env,server)
            elif '--recovery' in sys.argv:
                recovery(root,env,server)
            elif '--permissions' in sys.argv:
                permissions(root,env)
            elif '--powershell' in sys.argv:
                powershell(root,env)
            elif '--file-tools' in sys.argv:
                file_tools(root,env)
            elif '--images' in sys.argv:
                images(root,env)
            else:
                test(root,env)
            server.shutdown()
