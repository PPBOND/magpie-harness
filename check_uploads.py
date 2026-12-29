"""Isolated upload checks. Uses libzstd from Git for Windows or the system."""
import base64, ctypes as c, ctypes.util, gzip, hashlib, io, os, random, struct, tempfile, threading, zlib
from pathlib import Path
from check import Harness, Mock, ThreadingHTTPServer, png_chunk, requests

z = c.CDLL(ctypes.util.find_library("zstd") or "C:/Program Files/Git/mingw64/bin/libzstd.dll")
z.ZSTD_createDCtx.restype = c.c_void_p
z.ZSTD_freeDCtx.argtypes = [c.c_void_p]
z.ZSTD_decompress_usingDict.argtypes = [c.c_void_p,c.c_void_p,c.c_size_t,c.c_char_p,c.c_size_t,c.c_char_p,c.c_size_t]
z.ZSTD_decompress_usingDict.restype = c.c_size_t

def decode(data, dictionary=b""):
    ctx = z.ZSTD_createDCtx()
    try:
        out = c.create_string_buffer(8 << 20)
        n = z.ZSTD_decompress_usingDict(ctx,out,len(out),data,len(data),dictionary,len(dictionary))
        assert n <= len(out), n
        return out[:n]
    finally:
        z.ZSTD_freeDCtx(ctx)

def digest(data):
    return hashlib.sha256(data).digest()

def field(data):
    return ":" + base64.b64encode(digest(data)).decode() + ":"

class Uploads(Mock):
    def end_headers(self):
        if self.server.modern:
            self.send_header("X-Magpie-Upload","zstd")
        super().end_headers()

    def do_POST(self):
        s = self.server
        assert self.headers["Authorization"] == "Bearer fake-key"
        data = self.rfile.read(int(self.headers["Content-Length"]))
        scope = self.headers.get("X-Magpie-Dict-Session")
        mode = self.headers.get("X-Magpie-Images")
        enc = self.headers.get("Content-Encoding","raw")
        s.calls.append((mode or enc,len(data)))
        if mode:
            assert self.path == "/v1/magpie/image-cache"
            ack = None
            missing = b""
            if mode == "prepare-v1":
                ids = [(scope,data[i:i+32]) for i in range(0,len(data),32)]
                missing = bytes(k not in s.blocks for k in ids)
                if not any(missing):
                    raw = b"".join(base64.b64encode(s.blocks[k]) for k in ids)
                    ack = field(raw)
                    s.dicts[scope,ack] = raw
            else:
                assert self.headers["X-Magpie-Body-Digest"] == field(data)
                assert mode == "put-v1" or (mode == "batch-v1" and s.modern)
                while data:
                    if mode == "batch-v1":
                        n = int.from_bytes(data[:4],"big")
                        data = data[4:]
                    else:
                        n = len(data)
                    assert 0 < n <= min(98304,len(data))
                    s.blocks[scope,digest(data[:n])] = data[:n]
                    data = data[n:]
            self.send_response(200 if any(missing) else 204)
            self.send_header("X-Magpie-Images","v1")
            if s.modern: self.send_header("X-Magpie-Image-Batch","8")
            if ack: self.send_header("X-Magpie-Kept-Body",ack)
            self.end_headers()
            if any(missing): self.wfile.write(missing)
            return
        if enc == "dcz":
            dictionary = s.dicts[scope,self.headers["Available-Dictionary"]]
            assert data[8:40] == digest(dictionary)
            raw = decode(data[40:],dictionary)
            assert field(raw) == self.headers["X-Magpie-Body-Digest"]
        elif enc == "zstd":
            raw = decode(data)
        else:
            raw = gzip.decompress(data) if enc == "gzip" else data
        if s.failure:
            status,ack = s.failure
            s.failure = None
            self.send_response(status)
            if ack and status == 415: self.send_header("X-Magpie-Encoding-Miss","1")
            if ack and status == 529:
                s.dicts[scope,field(raw)] = raw
                self.send_header("X-Magpie-Kept-Body",field(raw))
            self.end_headers()
            return
        s.dicts[scope,field(raw)] = raw
        self.rfile = io.BytesIO(raw)
        self.headers.replace_header("content-length",str(len(raw)))
        del self.headers["content-encoding"]
        super().do_POST()

def run(s, root, modern):
    s.modern, s.failure = modern, None
    s.calls, s.blocks, s.dicts = [], {}, {}
    env = {k:v for k,v in os.environ.items() if not k.startswith(("MAGPIE_","ARCO_","ANTHROPIC_","CLAUDE_","CODEX_"))}
    env.update(HOME=root,USERPROFILE=root,ARCO_MAGPIE_HOME=root+"/history",LOCALAPPDATA=root,
               APPDATA=root,ARCO_HOME=root+"/arco",MAGPIE_BASE_URL=f"http://127.0.0.1:{s.server_port}",MAGPIE_API_KEY="fake-key")
    client = Harness(Path(root),env)
    new = lambda: client.call("session/new",dict(cwd=root))["sessionId"]
    code = "\n".join(p.read_text(encoding="utf8") for p in sorted(Path(__file__).parent.glob("src/*.rs")))
    try:
        sid = new()
        client.prompt(sid,"hello")
        s.calls.clear()
        client.prompt(sid,code)
        assert s.calls[-1][0] == ("zstd" if modern else "gzip"), s.calls
        client.prompt(sid,"second")
        point = client.call("_magpie/session/editPoint",dict(sessionId=sid,cwd=root,text="second",occurrence=1))
        client.call("_magpie/session/rollback",dict(sessionId=sid,cwd=root,beforeTurnId=point["turnId"],lastSeenUserMessageId=point["lastSeenUserMessageId"]))
        client.prompt(sid,"instead")
        assert s.calls[-1][0] == "dcz" and s.calls[-1][1] < 2048
        print("modern",modern,"text, next, rollback",s.calls)
        for ack in (False,True):
            sid = new()
            s.failure = (529,ack)
            s.calls.clear()
            client.prompt(sid,code,fail=True)
            client.prompt(sid,code)
            assert len(s.calls)==2 and (s.calls[-1][0]=="dcz")==ack,s.calls
        pixels = b"".join(b"\0"+row for row in [random.Random(71).randbytes(2400)]*450)
        def png(data,level):
            return (b"\x89PNG\r\n\x1a\n"+png_chunk(b"IHDR",struct.pack(">IIBBBBB",800,450,8,2,0,0,0))+
                    png_chunk(b"IDAT",zlib.compress(data,level))+png_chunk(b"IEND",b""))
        def image(data):
            s.calls.clear()
            client.call("session/prompt",dict(sessionId=new(),prompt=[dict(type="text",text="look"),
                dict(type="image",mimeType="image/png",data=base64.b64encode(data).decode())]))
            return base64.b64decode(requests[-1]["messages"][-1]["content"][1]["source"]["data"])
        assert len(image(png(pixels,0))) < len(pixels)//4
        rng = random.Random(17)
        noisy = png(b"".join(b"\0"+rng.randbytes(2400) for _ in range(450)),6)
        assert image(noisy) == noisy
        assert sum(mode in ("batch-v1","put-v1") for mode,_ in s.calls) == (2 if modern else 11),s.calls
        assert s.calls[-1][0]=="dcz"
        print("image requests",len(s.calls),"bytes",sum(size for _,size in s.calls))
        if modern:
            for ack in (True,False):
                client.prompt(new(),"hello")
                s.failure = (415,ack)
                s.calls.clear()
                client.prompt(new(),code,fail=not ack)
                assert [enc for enc,_ in s.calls] == (["zstd","gzip"] if ack else ["zstd"]),s.calls
    finally:
        client.close()

if __name__ == "__main__":
    with ThreadingHTTPServer(("127.0.0.1",0),Uploads) as server:
        threading.Thread(target=server.serve_forever,daemon=True).start()
        for modern in (False,True):
            with tempfile.TemporaryDirectory() as root: run(server,root,modern)
        server.shutdown()
    print("PASS negotiated uploads, independent decode, rollback, 529, 415 and image writes")
