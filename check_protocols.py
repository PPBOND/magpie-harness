"""Run synthetic stream and tool round trips with an isolated ACP harness."""
from check import Harness, ThreadingHTTPServer, BaseHTTPRequestHandler, Path, PNG
import base64, gzip, json, os, tempfile, threading

class Server(BaseHTTPRequestHandler):
    def log_message(self,*args): pass
    def do_POST(self):
        assert self.path == self.server.endpoint
        assert self.headers.get("authorization") == "Bearer fake-key"
        assert self.headers.get("x-magpie-agent") == "arco-magpie"
        raw=self.rfile.read(int(self.headers["Content-Length"]))
        if self.headers.get("Content-Encoding")=="gzip": raw=gzip.decompress(raw)
        body=json.loads(raw)
        self.send_response(200)
        self.send_header("Content-Type","text/event-stream")
        self.end_headers()
        def send(event):
            self.wfile.write(("data: "+json.dumps(event)+"\n\n").encode())
        self.server.calls+=1
        first=self.server.calls==1
        if self.server.calls==3:
            return
        if self.server.calls==4:
            self.server.received.set()
            assert self.server.release.wait(10)
        if self.server.calls==5:
            history=body.get('input',body.get('messages'))
            assert history[-1]['role']=='user' and history[-1]['content'][0]['text']=='correction'
            assert history[-2]['role']=='assistant'
        if self.path.endswith("responses"):
            assert body['store'] is False and body['tools'][0]['name']=='list_files'
            assert {'find','grep','write_file'} <= {tool['name'] for tool in body['tools']}
            if first:
                assert body['input'][-1]['content'][-1]['image_url'].endswith(PNG)
                output=[dict(type='function_call',name='read_file',call_id='tool-1',arguments='{"path":"picture.png"}')]
            else:
                if self.server.calls==2:
                    assert body['input'][-1]['type']=='function_call_output' and body['input'][-1]['call_id']=='tool-1'
                    assert body['input'][-1]['output'][0]['image_url'].endswith(PNG)
                send(dict(type="response.output_text.delta",delta="pong"))
                output=[dict(type="message",content=[dict(type="output_text",text="pong")])]
            send(dict(type='response.completed',response=dict(status='completed',output=output,usage=dict(total_tokens=18,output_tokens=4))))
        else:
            assert body['tools'][0]['function']['name']=='list_files'
            assert {'find','grep','write_file'} <= {tool['function']['name'] for tool in body['tools']}
            def chat(delta,stop=None):
                send(dict(choices=[dict(index=0,delta=delta,finish_reason=stop)]))
            if first:
                assert body['messages'][-1]['content'][-1]['image_url']['url'].endswith(PNG)
                chat(dict(tool_calls=[dict(index=0,id='tool-1',function=dict(name='read_file',arguments='{"path":'))]))
                chat(dict(tool_calls=[dict(index=0,function=dict(arguments='"picture.png"}'))]),"tool_calls")
            else:
                if self.server.calls==2:
                    assert body['messages'][-2]['role']=='tool' and body['messages'][-2]['tool_call_id']=='tool-1'
                    assert body['messages'][-1]['role']=='user' and body['messages'][-1]['content'][-1]['image_url']['url'].endswith(PNG)
                chat(dict(content='pong'))
                chat({},'stop')
            assert body["stream_options"]["include_usage"]
            self.wfile.write(b'data: \n\n')
            if self.server.tail_error and not first:
                send(dict(error=dict(message="usage unavailable")))
            else:
                send(dict(choices=[],usage=dict(prompt_tokens=1000,completion_tokens=7,total_tokens=1007,prompt_tokens_details=dict(cached_tokens=900))))
            self.wfile.write(b'data: [DONE]\n\n')

def test(endpoint,protocol):
    with tempfile.TemporaryDirectory() as d, ThreadingHTTPServer(('127.0.0.1',0),Server) as server:
        server.calls=0
        server.tail_error=protocol=='auto' and endpoint.endswith('completions')
        server.endpoint=endpoint
        threading.Thread(target=server.serve_forever,daemon=True).start()
        env={k:v for k,v in os.environ.items() if not k.startswith(('ANTHROPIC_','MAGPIE_','ARCO_'))}
        base='http://127.0.0.1:'+str(server.server_port)
        env.update(MAGPIE_BASE_URL=base+(endpoint if protocol=='auto' else ''), MAGPIE_PROTOCOL=protocol,
                   MAGPIE_API_KEY='fake-key',ARCO_MAGPIE_HOME=d+'/state')
        c=Harness(Path(d),env)
        try:
            sid=c.call("session/new",dict(cwd=d))['sessionId']
            (Path(d)/'picture.png').write_bytes(base64.b64decode(PNG))
            c.call('session/prompt',dict(sessionId=sid,prompt=[dict(type='image',mimeType='image/png',data=PNG)]))
            assert c.text()=='pong' and server.calls==2 and not c.asks
            assert [e['used'] for e in c.events if e['sessionUpdate']=='usage_update']==[18 if endpoint.endswith('responses') else 1007]*(1 if server.tail_error else 2)
            speeds=[e['_meta']['arco.dev/outputSpeed'] for e in c.events if 'arco.dev/outputSpeed' in e.get('_meta',{})]
            if server.tail_error:
                assert not speeds
            else:
                assert len(speeds)==1 and speeds[0]['basis']=='turnAverage'
                assert speeds[0]['tokens']==(8 if endpoint.endswith('responses') else 14) and speeds[0]['elapsedMicros']>0
            c.prompt(sid,"truncated",fail=True)
            assert server.calls==3
            server.received=threading.Event()
            server.release=threading.Event()
            for i,txt in enumerate(['first','correction'],800):
                c.send(dict(id=i,method='session/prompt',params=dict(sessionId=sid,prompt=[dict(type='text',text=txt)])))
                assert server.received.wait(10)
            c.call('session/options',{})
            server.release.set()
            pending={800,801}
            while pending:
                r=c.out.get(timeout=10)
                if r.get('method')=='session/update': continue
                assert r['result']['stopReason']=='end_turn'
                pending.remove(r['id'])
            assert server.calls==5
        finally:
            c.close()
            server.shutdown()
        print("PASS",protocol,endpoint,"tool loop, streaming, steering, no resend on truncation")

if __name__=="__main__":
    for endpoint,proto in [('/v1/responses','openai-responses'),('/v1/chat/completions','openai-completions')]:
        for mode in [proto,"auto"]:
            test(endpoint,mode)
