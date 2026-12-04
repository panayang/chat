"""Isolated Chrome smoke test with a self-signed local mock; never use real credentials."""
import asyncio, base64, json, os, signal, socket, ssl, struct, subprocess, tempfile, uuid, wave, zlib
from pathlib import Path
from aiohttp import web, ClientSession

ROOT=Path(__file__).resolve().parents[1] / 'dist'
SESSION=str(uuid.uuid4()); USER=str(uuid.uuid4()); SHARE=str(uuid.uuid4()); SHARE2=str(uuid.uuid4()); TOKEN='A'*43; TOKEN2='B'*43; TOKEN3='C'*43
state={'snapshot':None,'opens':0,'calls':0,'checks':0,'pending':{}}
QUOTE=str(uuid.uuid4()); MANAGED_SHARE=str(uuid.uuid4()); MANAGED_CHAT=str(uuid.uuid4())
state['share_active']=True; state['share_revocations']=0; state['created']=0; state['original_revoked']=False

def free_port():
 s=socket.socket(); s.bind(('127.0.0.1',0)); p=s.getsockname()[1]; s.close(); return p

async def handler(req):
 p=req.path
 if p=='/api/register': return web.json_response({'user_id':USER,'enrollment_token':'mock-enrollment'})
 if p=='/api/mfa/totp/start': return web.json_response({'secret_base32':'A'*103,'algorithm':'SHA512','digits':8,'period':30})
 if p=='/api/mfa/totp/confirm': return web.Response(status=204)
 if p=='/api/login/password': return web.json_response({'challenge':'mock-challenge'})
 if p=='/api/login/totp': return web.json_response({'session_id':SESSION,'session_token':'mock-session'})
 if p=='/api/account': return web.json_response({'user_id':USER})
 if p=='/api/models': return web.json_response({'usages':[{'usage':'conversation','capability':'chat','name':'Mock model','model_id':'mock-model','quote_id':QUOTE,'reservation_microusd':500,'settlement':'manual','accepts_images':True}]})
 if p.startswith('/api/generation/pending/'):
  state['checks']+=1; parts=p.split('/'); return web.json_response({'request_id':state['pending'].get((parts[-2],parts[-1]))})
 if p=='/api/generate/images' and req.method=='POST':
  raw=await req.read()
  if raw[:8]!=b'CHATIMG1': return web.Response(status=400)
  size=struct.unpack('<I',raw[8:12])[0]; meta=json.loads(raw[12:12+size]); bundle=raw[12+size:]
  if bundle[:8]!=b'CHATBL01' or meta['expected_quote_id']!=QUOTE or meta['expected_reservation_microusd']!=500: return web.Response(status=400)
  tree_size=struct.unpack('<I',bundle[8:12])[0]; tree=json.loads(bundle[12:12+tree_size]); state['image_generation']={'bundle':bundle,'meta':meta,'tree':tree}
  return web.json_response({'request_id':meta['request_id'],'text':'server image answer','refusal':None,'incomplete':False,'settlement':'manual','reserved_microusd':500})
 if p in ('/api/generate','/api/generate/stream') and req.method=='POST':
  body=await req.json(); state['calls']+=1
  if body.get('expected_quote_id')!=QUOTE or body.get('expected_reservation_microusd')!=500: return web.Response(status=409)
  tree=body['conversation']['conversation']; key=(tree['id'],body['leaf'])
  if key in state['pending']: return web.Response(status=409)
  state['pending'][key]=body['request_id']
  failed='uncertain test' in json.dumps(tree)
  if p=='/api/generate/stream':
   stream=web.StreamResponse(status=200,headers={'Content-Type':'text/event-stream'}); await stream.prepare(req)
   await stream.write(b'data: {"type":"delta","kind":"text","text":"mock provisional"}\n\n'); await asyncio.sleep(.3)
   event={'type':'error','request_id':body['request_id'],'error':'outcome_unknown','settlement':'manual','reserved_microusd':500} if failed else {'type':'completed','request_id':body['request_id'],'text':r'mock answer \(\frac{a}{b}\) \[x^2\] \(\unknowncommand{a_b}\)'+'\n[Listen](https://media.example.test/a.mp3) [Watch](https://media.example.test/b.webm)\n\n<audio controls src=\"https://media.example.test/mdx.mp3\" onload=\"window.mdxExecuted=1\"></audio>\n\n<video src=\"https://media.example.test/mdx.webm\"></video>','refusal':None,'incomplete':False,'settlement':'manual','reserved_microusd':500}
   try:
    await stream.write(('data: '+json.dumps(event)+'\n\n').encode()); await stream.write_eof()
   except ConnectionResetError: pass
   return stream
  if failed: return web.Response(status=502)
  return web.json_response({'request_id':body['request_id'],'text':'mock answer','refusal':None,'incomplete':False,'settlement':'manual','reserved_microusd':500})
 if p.startswith('/api/sessions/') and req.method=='DELETE': return web.Response(status=204)
 if p=='/api/conversations' and req.method=='GET':
  rows=[] if state['snapshot'] is None else [{'id':state['snapshot']['conversation']['id'],'revision':0,'updated_unix':1}]
  return web.json_response({'conversations':rows})
 if p.startswith('/api/conversations/') and p.endswith('/bundle') and req.method=='PUT':
  raw=await req.read()
  if raw[:8]!=b'CHATBL01' or req.headers.get('X-Chat-Expected-Revision')!='new': return web.Response(status=400)
  size=struct.unpack('<I',raw[8:12])[0]; state['bundle']=raw; state['snapshot']=json.loads(raw[12:12+size]); return web.json_response({'revision':0})
 if p.startswith('/api/conversations/') and p.endswith('/bundle') and req.method=='GET':
  return web.Response(body=state['bundle'],headers={'content-type':'application/octet-stream','x-chat-revision':'0'})
 if p.startswith('/api/conversations/') and req.method=='PUT':
  body=await req.json(); state['snapshot']=body['conversation']; return web.json_response({'revision':0})
 if p=='/api/shares' and req.method=='POST':
  state['created']+=1; share_token = TOKEN if state['created']==1 else TOKEN2 if state['created']==2 else TOKEN3; state.setdefault('share_bundles',{})[share_token]=state['bundle']; return web.json_response({'id':SHARE if state['created']==1 else SHARE2,'token':share_token})
 if p=='/api/shares' and req.method=='GET':
  rows=[{'id':MANAGED_SHARE,'conversation_id':MANAGED_CHAT,'recipient':None,'expires_unix':1900000000}] if state['share_active'] else []
  if not state['original_revoked']: rows.append({'id':SHARE,'conversation_id':MANAGED_CHAT,'recipient':None,'expires_unix':1900000000})
  return web.json_response({'shares':rows,'truncated':False})
 if p==f'/api/shares/{MANAGED_SHARE}' and req.method=='DELETE':
  state['share_active']=False; state['share_revocations']+=1; return web.Response(status=204)
 if p==f'/api/shares/{SHARE}' and req.method=='DELETE':
  state['original_revoked']=True; return web.Response(status=204)
 if p=='/api/shares/open-bundle':
  state['opens']+=1
  body=await req.json(); raw=state.get('share_bundles',{}).get(body.get('token'))
  if raw is None: return web.Response(status=400)
  return web.Response(body=raw,headers={'content-type':'application/octet-stream'})
 target=(ROOT / (p.lstrip('/') or 'index.html')).resolve()
 if not target.is_relative_to(ROOT.resolve()) or not target.is_file(): return web.Response(status=404)
 return web.FileResponse(target)

async def main():
 with tempfile.TemporaryDirectory(prefix='chat-web-smoke-') as tmp:
  cert=Path(tmp)/'cert.pem'; key=Path(tmp)/'key.pem'
  subprocess.run(['openssl','req','-x509','-newkey','rsa:2048','-nodes','-keyout',str(key),'-out',str(cert),'-days','1','-subj','/CN=chat.apich.org','-addext','subjectAltName=DNS:chat.apich.org'],check=True,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
  ctx=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); ctx.load_cert_chain(cert,key)
  app=web.Application(); app.router.add_route('*','/{tail:.*}',handler)
  runner=web.AppRunner(app,access_log=None); await runner.setup()
  port=free_port(); await web.TCPSite(runner,'127.0.0.1',port,ssl_context=ctx).start()
  debug=free_port()
  chrome=subprocess.Popen(['/usr/bin/google-chrome','--headless=new','--no-sandbox','--disable-gpu','--disable-background-networking','--no-proxy-server','--ignore-certificate-errors',f'--host-resolver-rules=MAP chat.apich.org:443 127.0.0.1:{port}, MAP * ~NOTFOUND',f'--remote-debugging-port={debug}',f'--user-data-dir={tmp}/chrome','https://chat.apich.org/'],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,start_new_session=True)
  try:
   async with ClientSession() as client:
    for _ in range(100):
     try:
      async with client.get(f'http://127.0.0.1:{debug}/json') as r: tabs=await r.json()
      tabs=[t for t in tabs if t.get('type')=='page' and t.get('url','').startswith('https://chat.apich.org')];
      if tabs: break
     except Exception: pass
     await asyncio.sleep(.1)
    else: raise RuntimeError('browser debugging endpoint unavailable')
    async with client.ws_connect(tabs[0]['webSocketDebuggerUrl'],max_msg_size=0) as ws:
     counter=0
     browser_events=[]
     async def cdp(method,params=None):
      nonlocal counter
      counter+=1; wanted=counter
      await ws.send_json({'id':wanted,'method':method,'params':params or {}})
      while True:
       msg=await ws.receive_json()
       if msg.get('method') in ('Runtime.exceptionThrown','Runtime.consoleAPICalled','Log.entryAdded'):
        browser_events.append(msg)
       if msg.get('id')==wanted:
        if 'error' in msg: raise RuntimeError(f'CDP {method} failed: {msg["error"]}')
        return msg['result']
     async def ev(js):
      value=await cdp('Runtime.evaluate',{'expression':js,'returnByValue':True,'awaitPromise':True})
      if value.get('exceptionDetails'): raise RuntimeError('JS evaluation failed')
      return value.get('result',{}).get('value')
     async def wait(js):
      for _ in range(150):
       if await ev(js): return
       await asyncio.sleep(.1)
      raise RuntimeError('timed out waiting for '+js[:100]+' page='+str(await ev("JSON.stringify({url:location.href,title:document.title,body:document.body.innerText.slice(0,200)})")))
     async def fill(label,value):
      script=f'''(()=>{{let e=document.querySelector('[aria-label="{label}"]'); if(!e) return false; e.value={json.dumps(value)}; e.dispatchEvent(new Event('input',{{bubbles:true}})); return true}})()'''
      if not await ev(script): raise RuntimeError('missing input '+label)
     async def select(label,value):
      script=f'''(()=>{{let e=document.querySelector('[aria-label="{label}"]'); if(!e) return false; e.value={json.dumps(value)}; e.dispatchEvent(new Event('change',{{bubbles:true}})); return true}})()'''
      if not await ev(script): raise RuntimeError('missing select '+label)
     async def set_file(label,path):
      doc=await cdp('DOM.getDocument'); root=doc['root']['nodeId']; element=await cdp('DOM.querySelector',{'nodeId':root,'selector':f'[aria-label="{label}"]'});
      if not element['nodeId']: raise RuntimeError('missing file input '+label)
      await cdp('DOM.setFileInputFiles',{'nodeId':element['nodeId'],'files':[str(path)]})
     async def click(text):
      script=f'''(()=>{{let e=[...document.querySelectorAll('button')].find(x=>x.textContent.trim()==={json.dumps(text,ensure_ascii=False)}); if(!e || e.disabled) return false; e.click(); return true}})()'''
      if not await ev(script): raise RuntimeError('button missing or disabled: '+text)
     await cdp('Runtime.enable'); await cdp('Log.enable'); await cdp('Page.reload')
     try: await wait("!!document.querySelector('[aria-label=Username]')")
     except Exception:
      print('BROWSER EVENTS',json.dumps(browser_events)[-6000:]); raise
     # Settings should not push the conversation and composer outside the viewport.
     for width, height in [(1024, 720), (390, 844)]:
      await cdp('Emulation.setDeviceMetricsOverride', {'width':width, 'height':height, 'deviceScaleFactor':1, 'mobile':False})
      layout = await ev("(()=>{const m=document.querySelector('.messages').getBoundingClientRect(), c=document.querySelector('[aria-label=Message]').getBoundingClientRect();return {messages:m.height,top:c.top,bottom:c.bottom,viewport:innerHeight}})()")
      if layout['messages'] < 80 or layout['top'] < 0 or layout['bottom'] > layout['viewport'] + 1:
       raise RuntimeError(f'chat layout outside viewport {width}x{height}: {layout}')
     await cdp('Emulation.clearDeviceMetricsOverride')
     ledger_test = await ev(r'''(async()=>{
       const first=await import('/byok-ledger.js'); const frame=document.createElement('iframe'); frame.style.display='none'; document.body.append(frame); const second=await frame.contentWindow.eval("import('/byok-ledger.js')");
       await first.configure(100,60,40); const a=crypto.randomUUID(), b=crypto.randomUUID();
       const results=await Promise.allSettled([first.begin(a,'text',100,60),second.begin(b,'text',100,60)]);
       if(results.filter(r=>r.status==='fulfilled').length!==1) throw Error('concurrent reservations');
       const one=results[0].status==='fulfilled', id=one?a:b, owner=one?first:second, other=one?second:first;
       const held=await Promise.allSettled([other.settle(id,70)]); if(held[0].status!=='rejected') throw Error('active settlement');
       await owner.end(id); await other.settle(id,70); await first.settle(id,70);
       const conflict=await Promise.allSettled([second.settle(id,71)]); if(conflict[0].status!=='rejected') throw Error('conflicting settlement');
       const snap=await second.inspect(); if(snap.spent!==70 || snap.reserved!==0 || snap.pending.length!==0) throw Error('ledger totals');
       const stale=await Promise.allSettled([first.begin(crypto.randomUUID(),'summary',99,40)]); if(stale[0].status!=='rejected') throw Error('stale policy');
       const denied=await Promise.allSettled([first.begin(crypto.randomUUID(),'summary',100,40)]); if(denied[0].status!=='rejected') throw Error('limit');
       await first.configure(200,60,40); const cancelled=crypto.randomUUID(); const pending=first.begin(cancelled,'summary',200,40).then(()=>true,()=>false); await first.end(cancelled); if(await pending) throw Error('cancelled reservation returned success');
       const afterCancel=await first.inspect(); if(afterCancel.pending.some(item=>item.id===cancelled)) await first.settle(cancelled,0);
       await first.configureTool('search',15); const staleTool=await Promise.allSettled([second.begin(crypto.randomUUID(),'search',200,14)]); if(staleTool[0].status!=='rejected') throw Error('stale tool policy');
       frame.remove(); await new Promise((resolve,reject)=>{let r=indexedDB.deleteDatabase('chat-byok-ledger-v1');r.onsuccess=resolve;r.onerror=reject;r.onblocked=reject}); return true;
     })()''')
     if not ledger_test: raise RuntimeError('browser budget ledger test failed')
     await ev("document.querySelectorAll('details').forEach(e => e.open=true)")
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='保存预算').disabled")
     await fill('Budget limit','1000000'); await fill('Text maximum','10000'); await fill('Summary maximum','10000'); await click('保存预算')
     await wait("document.querySelector('[aria-label=\"Budget status\"]').textContent.includes('limit: 1000000')")
     await select('Budget tool task','search'); await fill('Tool maximum','5000'); await click('保存工具上界')
     await wait("(async()=>((await (await import('/byok-ledger.js')).inspect()).tools||{}).search===5000)()")
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='保存工具上界').disabled"); await select('Budget tool task','fetch'); await fill('Tool maximum','5000'); await click('保存工具上界')
     await wait("(async()=>((await (await import('/byok-ledger.js')).inspect()).tools||{}).fetch===5000)()")
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='保存工具上界').disabled"); await select('Budget tool task','ocr'); await fill('Tool maximum','5000'); await click('保存工具上界')
     await wait("(async()=>((await (await import('/byok-ledger.js')).inspect()).tools||{}).ocr===5000)()")
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='保存工具上界').disabled"); await select('Budget tool task','asr'); await fill('Tool maximum','5000'); await click('保存工具上界')
     await wait("(async()=>((await (await import('/byok-ledger.js')).inspect()).tools||{}).asr===5000)()")
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='保存工具上界').disabled"); await select('Budget tool task','tts'); await fill('Tool maximum','5000'); await click('保存工具上界')
     await wait("(async()=>((await (await import('/byok-ledger.js')).inspect()).tools||{}).tts===5000)()")
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='保存工具上界').disabled"); await select('Budget tool task','image'); await fill('Tool maximum','5000'); await click('保存工具上界')
     await wait("(async()=>((await (await import('/byok-ledger.js')).inspect()).tools||{}).image===5000)()")
     await select('Model entry','openai_astra'); await click('加载模型表单')
     await fill('Model display name','Browser Test Model'); await click('写入模型草稿')
     await wait("document.querySelector('[aria-label=\"Model catalog TOML\"]').value.includes('Browser Test Model')")
     if await ev("document.querySelector('[aria-label=\"Model\"]').innerText.includes('Browser Test Model')"): raise RuntimeError('model applied before confirmation')
     await click('验证、应用并保存'); await wait("document.querySelector('[aria-label=\"Model\"]').innerText.includes('Browser Test Model')")
     await select('Usage entry','memory_summary'); await click('加载用途表单'); await select('Usage model','openai_astra'); await click('写入用途草稿')
     draft=await ev("document.querySelector('[aria-label=\"Model catalog TOML\"]').value")
     import tomllib
     if tomllib.loads(draft)['routes']['memory_summary']['model']!='openai_astra': raise RuntimeError('usage route not updated')
     if '# Reviewed 2026-12-03' not in draft: raise RuntimeError('catalog comments lost')
     await select('Model entry','openai_astra'); await click('加载模型表单')
     await fill('Model catalog TOML',draft+'\n# externally changed\n'); await click('写入模型草稿')
     await wait("document.body.innerText.includes('草稿已变化，请重新加载表单')")
     if not (await ev("document.querySelector('[aria-label=\"Model catalog TOML\"]').value")).endswith('# externally changed\n'): raise RuntimeError('stale form overwrote draft')
     await fill('New username','testuser'); await fill('Invite code','test-invite'); await fill('New password','correct unique password 927!'); await fill('Confirm password','correct unique password 927!')
     await click('1. 使用邀请码注册'); await wait("document.body.innerText.includes('账户待激活')")
     await click('2. 生成 TOTP 密钥'); await wait("!!document.querySelector('[aria-label=\"TOTP enrollment QR\"] svg path')")
     if await ev("document.querySelector('[aria-label=\"TOTP enrollment QR\"]').innerHTML.includes('A'.repeat(103))"): raise RuntimeError('QR markup exposed plaintext secret')
     await fill('Enrollment TOTP code','12345678'); await click('3. 验证并激活')
     await wait("document.body.innerText.includes('账户已激活')")
     if await ev("!!document.querySelector('[aria-label=\"TOTP enrollment QR\"] svg')"): raise RuntimeError('QR remained after activation')
     await ev(r'''(()=>{const original=window.fetch; window.memoryRequests=[]; window.summaryRequests=[]; window.summaryMode='ok'; window.toolRequests=[]; window.toolMode='fail'; window.searchRequests=[]; window.fileRequests=[]; window.fileMode='ok'; window.imageRequests=[]; window.imageMode='ok'; window.fetch=async (req,...args)=>{if(typeof req!=='string' && (req.url.startsWith('https://api.openai.com/') || req.url.startsWith('https://api.deepseek.com/'))) {if(req.url.endsWith('/v1/tools/ocr')){const form=await req.clone().formData(); window.fileRequests.push({kind:'ocr',name:form.get('file').name,purpose:form.get('purpose'),content:await form.get('file').text()});const response=()=>new Response(JSON.stringify({id:'ocr-test',object:'ocr.result',created:1,purpose:form.get('purpose'),page_count:1,pages:[{index:0,text:'mock OCR text',finish_reason:'stop'}],usage:{input_tokens:1,output_tokens:1,total_tokens:2}}),{status:200});if(window.fileMode==='hang-ocr')return new Promise(resolve=>window.finishOCR=()=>resolve(response()));return response()} if(req.url.endsWith('/v1/tools/asr')){const form=await req.clone().formData();window.fileRequests.push({kind:'asr',name:form.get('file').name});const response=()=>new Response(JSON.stringify({request_id:'asr-test',text:'mock transcript',duration_ms:1000}),{status:200});if(window.fileMode==='hang-asr')return new Promise(resolve=>window.finishASR=()=>resolve(response()));return response()} if(req.url.endsWith('/v1/audio/transcriptions')){const form=await req.clone().formData();const file=form.get('file');window.fileRequests.push({kind:'openai-asr',name:file.name,mime:file.type,content:await file.text(),model:form.get('model'),prompt:form.get('prompt'),keywords:form.getAll('keywords[]'),languages:form.getAll('languages[]'),temperature:form.get('temperature')});const response=()=>new Response(JSON.stringify({text:'OpenAI mock transcript',languages:[{code:'en'}],usage:{type:'duration',seconds:2}}),{status:200});if(window.fileMode==='hang-openai')return new Promise(resolve=>window.finishOpenAI=()=>resolve(response()));return response()} const body=JSON.parse(await req.clone().text()); if(req.url.endsWith('/v1/images/generations') || req.url.endsWith('/v1/images/edits')) { window.imageRequests.push({url:req.url,body}); const response=()=>new Response(JSON.stringify({created:1,output_format:'png',data:[{b64_json:'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Y9ZlWQAAAAASUVORK5CYII='}]}),{status:200,headers:{'Content-Type':'application/json'}}); if(window.imageMode==='hang')return new Promise(resolve=>window.finishImage=()=>resolve(response())); return response(); } if(req.url.endsWith('/v1/tools/search')){window.searchRequests.push({kind:'search',body});return new Response(JSON.stringify({results:[{title:'mock result',url:'https://example.test/a',snippet:'snippet',summary:'summary',content:''}]}),{status:200})} if(req.url.endsWith('/v1/tools/fetch')){window.searchRequests.push({kind:'fetch',body});return new Response(JSON.stringify({title:'mock page',content:'page body'}),{status:200})} if(body.tools){window.toolRequests.push(body);let round=window.toolRequests.length%2;let output=round?[{type:'function_call',call_id:'call-1',name:'memory_upsert',arguments:JSON.stringify({id:null,category:'preference',text:'model remembers blueberries',tags:[]})}]:[{type:'message',content:[{type:'output_text',text:'tool answer'}]}];const finish=()=>new Response(JSON.stringify({status:!round&&window.toolMode==='fail'?'incomplete':'completed',output}),{status:200,headers:{'Content-Type':'application/json'}});if(!round&&window.toolMode==='hang')return new Promise(resolve=>window.finishTool=()=>resolve(finish()));return finish()} if(!body.stream){window.summaryRequests.push(body); const output=()=>new Response(JSON.stringify({status:window.summaryMode==='incomplete'?'incomplete':'completed',output:[{type:'message',content:[{type:'output_text',text:'prefers jasmine tea'}]}]}),{status:200,headers:{'Content-Type':'application/json'}}); if(window.summaryMode==='hang') return new Promise(resolve=>window.finishSummary=()=>resolve(output())); return output()} window.memoryRequests.push(body); const response={type:'response.completed',response:{status:'completed',output:[{type:'message',content:[{type:'output_text',text:'memory mock answer'}]}]}}; return new Response('event: response.completed\ndata: '+JSON.stringify(response)+'\n\n',{status:200,headers:{'Content-Type':'text/event-stream'}})} return original(req,...args)}})()''')
     await ev("(()=>{let e=document.querySelector('[placeholder=\"API key\"]');e.value='mock-key';e.dispatchEvent(new Event('input',{bubbles:true}))})()")
     # Agnes uses its documented Chat Completions endpoint and budget reservation.
     await ev(r'''(()=>{const original=window.fetch; window.agnesRequests=[]; window.fetch=async(req,...args)=>{if(typeof req!=='string' && req.url==='https://apihub.agnes-ai.com/v1/chat/completions'){const body=JSON.parse(await req.clone().text());window.agnesRequests.push({body,authorization:req.headers.get('authorization')});return new Response(JSON.stringify({choices:[{message:{role:'assistant',content:'agnes mock answer'},finish_reason:'stop'}],usage:{prompt_tokens:2,completion_tokens:3}}),{status:200,headers:{'Content-Type':'application/json'}})}return original(req,...args)}})()''')
     agnes_budget_before = await ev("(async()=>((await (await import('/byok-ledger.js')).inspect()).pending.map(p=>p.id)))()")
     await select('Model','agnes_30_flash'); await ev("(()=>{let e=document.querySelector('[placeholder=\"API key\"]');e.value='agnes-test-key';e.dispatchEvent(new Event('input',{bubbles:true}))})()")
     await click('确认文本模型和费用上界'); await fill('Message','first Agnes prompt'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()"); await wait("window.agnesRequests.length===1 && document.body.innerText.includes('agnes mock answer')")
     await fill('Message','second Agnes prompt'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()"); await wait("window.agnesRequests.length===2")
     if not await ev("window.agnesRequests[0].authorization==='Bearer agnes-test-key' && window.agnesRequests[1].body.messages.some(m=>m.content==='first Agnes prompt') && window.agnesRequests[1].body.messages.some(m=>m.content==='second Agnes prompt')"): raise RuntimeError('Agnes request authentication or selected branch invalid')
     await wait("!document.querySelector('[aria-label=Message]').form.querySelector('button').disabled")
     await ev("['Enable memory','Conversation memory write','Prompt memory write'].forEach(name=>document.querySelector('[aria-label=\"'+name+'\"]').click())")
     await fill('Message','do not write'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()"); await wait("document.body.innerText.includes('Agnes 暂不支持模型写入记忆')")
     if await ev("window.agnesRequests.length!==2"): raise RuntimeError('Agnes sent unsupported memory write')
     await ev("['Enable memory','Conversation memory write','Prompt memory write'].forEach(name=>document.querySelector('[aria-label=\"'+name+'\"]').click())")
     await ev("(async()=>{let m=await import('/byok-ledger.js');let s=await m.inspect();for(const p of s.pending)if(!"+json.dumps(agnes_budget_before)+".includes(p.id))await m.settle(p.id,0)})()")
     await click('+ 新对话')
     # Gemini Interactions preserves provider thought steps across the selected branch.
     await ev(r'''(()=>{const original=window.fetch;window.geminiRequests=[];window.fetch=async(req,...args)=>{if(typeof req!=='string' && req.url==='https://generativelanguage.googleapis.com/v1beta/interactions'){const body=JSON.parse(await req.clone().text());window.geminiRequests.push({body,key:req.headers.get('x-goog-api-key')});return new Response(JSON.stringify({status:'completed',steps:[{type:'thought',signature:'mock-signature'},{type:'model_output',content:[{type:'text',text:'Gemini mock answer'}]}]}),{status:200,headers:{'Content-Type':'application/json'}})}return original(req,...args)}})()''')
     await select('Model','gemini_4_carbon'); await ev("(()=>{let e=document.querySelector('[placeholder=\"API key\"]');e.value='gemini-test-key';e.dispatchEvent(new Event('input',{bubbles:true}))})()")
     await click('确认文本模型和费用上界'); await fill('Message','first Gemini prompt'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()"); await wait("window.geminiRequests.length===1 && document.body.innerText.includes('Gemini mock answer')")
     await wait("!document.querySelector('[aria-label=Message]').form.querySelector('button').disabled"); await fill('Message','second Gemini prompt'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()"); await wait("window.geminiRequests.length===2")
     if not await ev("window.geminiRequests[0].key==='gemini-test-key' && window.geminiRequests[0].body.store===false && window.geminiRequests[1].body.input.some(s=>s.type==='thought' && s.signature==='mock-signature') && window.geminiRequests[1].body.input.some(s=>s.type==='model_output')"): raise RuntimeError('Gemini authentication or original steps invalid')
     await wait("!document.querySelector('[aria-label=Message]').form.querySelector('button').disabled")
     await ev("['Enable memory','Conversation memory read','Prompt memory read'].forEach(name=>document.querySelector('[aria-label=\"'+name+'\"]').click())"); await fill('Message','keep Gemini draft'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()"); await wait("document.body.innerText.includes('Gemini 暂不支持读取或写入记忆')")
     if await ev("window.geminiRequests.length!==2 || document.querySelector('[aria-label=Message]').value!=='keep Gemini draft'"): raise RuntimeError('Gemini read denial lost draft or sent a request')
     await ev("['Conversation memory read','Prompt memory read','Conversation memory write','Prompt memory write'].forEach(name=>document.querySelector('[aria-label=\"'+name+'\"]').click())"); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()")
     if await ev("window.geminiRequests.length!==2 || document.querySelector('[aria-label=Message]').value!=='keep Gemini draft'"): raise RuntimeError('Gemini write denial lost draft or sent a request')
     await ev("['Enable memory','Conversation memory write','Prompt memory write'].forEach(name=>document.querySelector('[aria-label=\"'+name+'\"]').click())")
     await select('Model','gemini_4_neon'); await ev("(()=>{let e=document.querySelector('[placeholder=\"API key\"]');e.value='gemini-test-key';e.dispatchEvent(new Event('input',{bubbles:true}))})()"); await click('确认文本模型和费用上界'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()"); await wait("document.body.innerText.includes('Gemini 的原始历史不可用')")
     if await ev("window.geminiRequests.length!==2 || document.querySelector('[aria-label=Message]').value!=='keep Gemini draft'"): raise RuntimeError('Gemini missing history lost draft or sent a request')
     # Plaintext export/import preserves the private provider steps for replay.
     await click('导出')
     gemini_export = await ev("document.querySelector('[aria-label=\"History JSON\"]').value")
     if 'mock-signature' not in gemini_export or json.loads(gemini_export).get('version') != 3: raise RuntimeError('Gemini export lost provider steps or v3 version')
     await click('+ 新对话'); await fill('History JSON',gemini_export); await click('导入')
     await select('Model','gemini_4_carbon'); await ev("(()=>{let e=document.querySelector('[placeholder=\"API key\"]');e.value='gemini-test-key';e.dispatchEvent(new Event('input',{bubbles:true}))})()")
     await click('确认文本模型和费用上界'); await fill('Message','resumed Gemini prompt'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()")
     await wait("window.geminiRequests.length===3 && !document.querySelector('[aria-label=Message]').form.querySelector('button').disabled")
     if not await ev("window.geminiRequests[2].body.input.filter(s=>s.type==='thought' && s.signature==='mock-signature').length===2"): raise RuntimeError('Gemini restored history did not replay steps')
     bad_gemini_export = json.loads(gemini_export)
     bad_steps = next(iter(bad_gemini_export['conversation']['gemini_steps'].values()))['steps']
     next(step for step in bad_steps if step['type']=='model_output')['content'][0]['text']='mismatched imported output'
     await click('+ 新对话'); await fill('History JSON',json.dumps(bad_gemini_export)); await click('导入')
     await fill('Message','keep invalid history draft'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()")
     await wait("document.body.innerText.includes('Gemini 的原始历史不可用')")
     if await ev("window.geminiRequests.length!==3 || document.querySelector('[aria-label=Message]').value!=='keep invalid history draft'"): raise RuntimeError('invalid Gemini import sent request or lost draft')
     await ev("(async()=>{let m=await import('/byok-ledger.js');let s=await m.inspect();for(const p of s.pending)if(!"+json.dumps(agnes_budget_before)+".includes(p.id))await m.settle(p.id,0)})()")
     await click('+ 新对话'); await select('Model','openai_astra'); await ev("(()=>{let e=document.querySelector('[placeholder=\"API key\"]');e.value='mock-key';e.dispatchEvent(new Event('input',{bubbles:true}))})()")
     await fill('Memory text','jasmine tea preference'); await click('保存记忆')
     await ev("document.querySelector('[aria-label=\"Enable memory\"]').click(); document.querySelector('[aria-label=\"Conversation memory read\"]').click()")
     await fill('Memory summary API key','mock-summary-key'); await ev("window.summaryMode='incomplete'"); await click('发送全部 L2 并更新 L1'); await wait("document.body.innerText.includes('请先核实总结模型和费用上界')")
     if await ev('window.summaryRequests.length!==0'): raise RuntimeError('unapproved summary was sent')
     await click('核实总结模型和上界'); await click('发送全部 L2 并更新 L1')
     await wait("document.body.innerText.includes('总结失败、被拒绝或不完整')")
     if await ev("document.querySelector('[aria-label=\"Memory summary\"]').textContent.length > 0"): raise RuntimeError('incomplete summary was saved')
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实总结模型和上界').disabled"); await ev("window.summaryMode='hang'"); await click('核实总结模型和上界'); await click('发送全部 L2 并更新 L1'); await wait('window.summaryRequests.length===2'); await click('停止等待总结'); await ev("window.finishSummary()")
     if await ev("document.querySelector('[aria-label=\"Memory summary\"]').textContent.length > 0"): raise RuntimeError('cancelled summary was saved')
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实总结模型和上界').disabled"); await ev("window.summaryMode='ok'"); await click('核实总结模型和上界'); await click('发送全部 L2 并更新 L1')
     await wait("document.querySelector('[aria-label=\"Memory summary\"]').textContent.includes('prefers jasmine tea')")
     if not await ev("window.summaryRequests.length===3 && JSON.stringify(window.summaryRequests[2].input).includes('jasmine tea preference')"): raise RuntimeError('summary did not receive L2')
     await fill('Message','jasmine tea first'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()"); await wait("document.body.innerText.includes('请先确认文本模型和费用上界')")
     if await ev('window.memoryRequests.length!==0'): raise RuntimeError('unapproved text was sent')
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='确认文本模型和费用上界').disabled"); await click('确认文本模型和费用上界')
     await ev("(()=>{let e=document.querySelector('[placeholder=\"API key\"]');e.value='different-key';e.dispatchEvent(new Event('input',{bubbles:true}))})()")
     await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()"); await wait("document.body.innerText.includes('请先确认文本模型和费用上界')")
     if await ev('window.memoryRequests.length!==0'): raise RuntimeError('changed key retained text approval')
     await ev("(()=>{let e=document.querySelector('[placeholder=\"API key\"]');e.value='mock-key';e.dispatchEvent(new Event('input',{bubbles:true}))})()")
     await click('确认文本模型和费用上界'); await fill('Message','changed after approval'); await fill('Message','jasmine tea first'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()")
     await wait('window.memoryRequests.length===1 && document.body.innerText.includes("memory mock answer")')
     if await ev("JSON.stringify(window.memoryRequests[0]).includes('jasmine tea preference')"): raise RuntimeError('memory sent without prompt permission')
     await ev("document.querySelector('[aria-label=\"Prompt memory read\"]').click()")
     await wait("!document.querySelector('[aria-label=Message]').form.querySelector('button').disabled"); await fill('Message','jasmine tea second'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()")
     await wait('window.memoryRequests.length===2')
     if not await ev("JSON.stringify(window.memoryRequests[1].input).includes('jasmine tea preference')"): raise RuntimeError('authorized memory missing')
     if not await ev("JSON.stringify(window.memoryRequests[1].input).includes('prefers jasmine tea')"): raise RuntimeError('authorized L1 summary missing')
     if await ev("JSON.stringify(window.memoryRequests[1].instructions||'').includes('jasmine tea preference')"): raise RuntimeError('memory elevated into instructions')
     await wait("!document.querySelector('[aria-label=Message]').form.querySelector('button').disabled")
     await fill('Memory snapshot passphrase','a long unique memory passphrase 731!'); await fill('Confirm memory snapshot passphrase','a long unique memory passphrase 731!'); await click('准备加密记忆')
     await wait("!![...document.querySelectorAll('a')].find(x=>x.textContent.trim()==='下载加密记忆')")
     archive=await ev("(async()=>{let a=[...document.querySelectorAll('a')].find(x=>x.textContent.trim()==='下载加密记忆');let bytes=new Uint8Array(await (await fetch(a.href)).arrayBuffer());return {name:a.download,data:btoa(String.fromCharCode(...bytes))}})()")
     archive_path=Path(tmp)/archive['name']; archive_path.write_bytes(base64.b64decode(archive['data']))
     await fill('Memory text','temporary later fact'); await click('保存记忆')
     document=await cdp('DOM.getDocument'); root=document['root']['nodeId']; element=await cdp('DOM.querySelector',{'nodeId':root,'selector':'[aria-label="Import memory snapshot"]'}); node=element['nodeId']
     await fill('Memory snapshot passphrase','wrong password for test 731!'); await cdp('DOM.setFileInputFiles',{'nodeId':node,'files':[str(archive_path)]}); await wait("document.body.innerText.includes('记忆解密失败')")
     await fill('Memory snapshot passphrase','a long unique memory passphrase 731!'); await cdp('DOM.setFileInputFiles',{'nodeId':node,'files':[str(archive_path)]}); await wait("document.body.innerText.includes('记忆已解密，请确认替换')")
     await fill('Memory text','change after preview'); await click('保存记忆'); await click('确认替换记忆'); await wait("document.body.innerText.includes('记忆已改变，请重新导入')")
     await fill('Memory snapshot passphrase','a long unique memory passphrase 731!'); await cdp('DOM.setFileInputFiles',{'nodeId':node,'files':[str(archive_path)]}); await wait("document.body.innerText.includes('记忆已解密，请确认替换')")
     await click('确认替换记忆'); await wait("document.body.innerText.includes('记忆已替换，读取已关闭')")
     if await ev("document.querySelector('[aria-label=\"Enable memory\"]').checked || document.querySelector('[aria-label=\"Conversation memory read\"]').checked"): raise RuntimeError('import enabled memory access')
     if not await ev("document.querySelector('[aria-label=\"Memory summary\"]').textContent.includes('prefers jasmine tea')"): raise RuntimeError('memory summary was not restored')
     await select('Chat storage mode','local'); await fill('Memory snapshot passphrase','a long local memory passphrase 431!'); await fill('Confirm memory snapshot passphrase','a long local memory passphrase 431!'); await click('加密并保存记忆到本地'); await wait("document.body.innerText.includes('加密记忆已保存到本地')")
     await wait("document.querySelector('[aria-label=\"Local memory snapshot\"]').options.length===2")
     memory_id=await ev("document.querySelector('[aria-label=\"Local memory snapshot\"]').options[1].value")
     if not await ev("(async()=>{let m=await import('/local-memory.js');let f=await m.load("+json.dumps(memory_id)+");return !new TextDecoder().decode(await f.arrayBuffer()).includes('jasmine tea')})()"): raise RuntimeError('local memory contained plaintext')
     if not await ev("(async()=>{let f=document.createElement('iframe');f.style.display='none';document.body.append(f);let m=await f.contentWindow.eval(\"import('/local-memory.js')\");let found=JSON.parse(await m.list()).includes("+json.dumps(memory_id)+");f.remove();return found})()"): raise RuntimeError('local memory unavailable in fresh browser context')
     await select('Local memory snapshot',memory_id); await fill('Memory text','temporary local-only fact'); await click('保存记忆')
     await fill('Memory snapshot passphrase','incorrect local memory passphrase'); await click('解密本地记忆'); await wait("document.body.innerText.includes('记忆解密失败')")
     if not await ev("document.querySelector('[aria-label=\"Memory fact\"]').innerText.includes('temporary local-only fact')"): raise RuntimeError('failed decryption changed memory')
     await fill('Memory snapshot passphrase','a long local memory passphrase 431!'); await click('解密本地记忆'); await wait("document.body.innerText.includes('记忆已解密，请确认替换')")
     await click('确认替换记忆'); await wait("document.body.innerText.includes('记忆已替换，读取已关闭')")
     if await ev("document.querySelector('[aria-label=\"Memory fact\"]').innerText.includes('temporary local-only fact') || document.querySelector('[aria-label=\"Enable memory\"]').checked"): raise RuntimeError('local memory restore did not replace or disabled access')
     await click('选择删除本地记忆');
     if not await ev("(async()=>JSON.parse(await (await import('/local-memory.js')).list()).includes("+json.dumps(memory_id)+"))()"): raise RuntimeError('local memory deleted before confirmation')
     await click('确认删除本地记忆'); await wait("document.body.innerText.includes('本地记忆快照已删除')"); await wait("document.querySelector('[aria-label=\"Local memory snapshot\"]').options.length===1")
     await select('Chat storage mode','temporary');
     if not await ev("[...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='加密并保存记忆到本地').disabled"): raise RuntimeError('temporary mode allows local memory saving')
     await select('Chat storage mode','sync')
     await ev("document.querySelector('[aria-label=\"Enable memory\"]').click(); document.querySelector('[aria-label=\"Conversation memory write\"]').click(); document.querySelector('[aria-label=\"Prompt memory write\"]').click()")
     await fill('Message','remember blueberries'); await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='确认文本模型和费用上界').disabled"); await click('确认文本模型和费用上界'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()")
     await wait("window.toolRequests.length===2 && document.body.innerText.includes('请求失败')")
     if await ev("document.querySelector('[aria-label=\"Memory fact\"]').innerText.includes('model remembers blueberries')"): raise RuntimeError('failed tool loop committed memory')
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='确认文本模型和费用上界').disabled"); await ev("window.toolMode='hang'"); await click('确认文本模型和费用上界'); await click('重试'); await wait('window.toolRequests.length===4'); await click('停止生成'); await ev('window.finishTool()')
     if await ev("document.querySelector('[aria-label=\"Memory fact\"]').innerText.includes('model remembers blueberries')"): raise RuntimeError('cancelled tool loop committed memory')
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='确认文本模型和费用上界').disabled"); await ev("window.toolMode='ok'"); await click('确认文本模型和费用上界'); await click('重试'); await wait("document.body.innerText.includes('模型已更新 L2')")
     if not await ev("window.toolRequests.length===6 && document.querySelector('[aria-label=\"Memory fact\"]').innerText.includes('model remembers blueberries')"): raise RuntimeError('authorized model memory write missing')
     budget=await ev("(async()=>await (await import('/byok-ledger.js')).inspect())()")
     if budget['reserved']!=80000 or len(budget['pending'])!=8: raise RuntimeError('paid operations did not each retain a reservation')
     await fill('Budget request ID',budget['pending'][0]['id']); await fill('Actual cost','123'); await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='确认已核账并结算').disabled"); await click('确认已核账并结算')
     await wait("document.querySelector('[aria-label=\"Budget status\"]').textContent.includes('spent: 123')")
     await fill('Memory summary API key','mock-summary-key'); await click('核实总结模型和上界')
     await ev("(async()=>await (await import('/byok-ledger.js')).configure(0,10000,10000))()")
     await click('发送全部 L2 并更新 L1'); await wait("document.body.innerText.includes('预算预留失败，未发送')")
     if await ev('window.summaryRequests.length!==3'): raise RuntimeError('stale budget policy dispatched a request')
     await wait("document.querySelector('[aria-label=\"Budget status\"]').textContent.includes('limit: 0')")
     await fill('Budget limit','1000000'); await click('保存预算'); await wait("document.querySelector('[aria-label=\"Budget status\"]').textContent.includes('limit: 1000000')")
     await fill('Search API key','mock-search-key'); await fill('Search query','initial query'); await click('搜索'); await wait("document.body.innerText.includes('请先核实该工具的输入和费用上界')")
     if await ev('window.searchRequests.length!==0'): raise RuntimeError('unapproved search was sent')
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实搜索和上界').disabled"); await click('核实搜索和上界'); await fill('Search query','changed query'); await click('搜索')
     if await ev('window.searchRequests.length!==0'): raise RuntimeError('stale search approval was accepted')
     await click('核实搜索和上界'); await click('搜索'); await wait("document.body.innerText.includes('mock result')")
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实选中网址和上界').disabled"); await click('核实选中网址和上界'); await fill('URL to fetch','https://example.test/other'); await click('获取页面')
     if await ev('window.searchRequests.length!==1'): raise RuntimeError('stale fetch approval was accepted')
     await click('核实选中网址和上界'); await click('获取页面'); await wait("document.body.innerText.includes('page body')")
     if not await ev("window.searchRequests.length===2 && window.searchRequests[0].kind==='search' && window.searchRequests[1].kind==='fetch'"): raise RuntimeError('search and fetch calls not dispatched correctly')
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实指定网址和上界').disabled"); await click('核实指定网址和上界'); await click('获取指定网址'); await wait("window.searchRequests.length===3")
     after_tools=await ev("(async()=>await (await import('/byok-ledger.js')).inspect())()")
     if sorted(p['task'] for p in after_tools['pending'] if p['task'] in ('search','fetch'))!=['fetch','fetch','search']: raise RuntimeError('search or fetch reservation missing')
     one=Path(tmp)/'one'; two=Path(tmp)/'two'; one.mkdir(); two.mkdir(); (one/'same.pdf').write_bytes(b'%PDF-a'); (two/'same.pdf').write_bytes(b'%PDF-b')
     await fill('OCR API key','mock-ocr-key'); await set_file('OCR file',one/'same.pdf'); await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实 OCR 文件和上界').disabled"); await click('开始识别'); await wait("document.body.innerText.includes('请先核实 OCR 文件和费用上界')")
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实 OCR 文件和上界').disabled"); await click('核实 OCR 文件和上界'); await set_file('OCR file',two/'same.pdf'); await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实 OCR 文件和上界').disabled"); await click('开始识别')
     if await ev('window.fileRequests.length!==0'): raise RuntimeError('changed OCR file reused approval')
     await click('核实 OCR 文件和上界'); (two/'same.pdf').write_bytes(b'%PDF-c'); await click('开始识别'); await wait("document.body.innerText.includes('mock OCR text')")
     for folder, sample in ((one,b'\x00\x00'),(two,b'\x01\x00')):
      with wave.open(str(folder/'same.wav'),'wb') as audio: audio.setnchannels(1); audio.setsampwidth(2); audio.setframerate(16000); audio.writeframes(sample*160)
     await select('Transcription model','deepseek_asr'); await fill('Transcription API key','mock-asr-key'); await set_file('Transcription file',one/'same.wav'); await wait("document.body.innerText.includes('音频已准备')")
     await click('开始转写'); await wait("document.body.innerText.includes('请先核实音频和费用上界')")
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实音频和上界').disabled"); await click('核实音频和上界'); await set_file('Transcription file',two/'same.wav'); await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实音频和上界').disabled"); await click('开始转写')
     if await ev('window.fileRequests.length!==1'): raise RuntimeError('changed audio file reused approval')
     await click('核实音频和上界'); await click('开始转写'); await wait("document.body.innerText.includes('mock transcript')")
     if not await ev("window.fileRequests.length===2 && window.fileRequests[0].name==='document' && window.fileRequests[0].content==='%PDF-b' && window.fileRequests[1].name==='audio.wav'"): raise RuntimeError('OCR or ASR upload incorrect')
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实 OCR 文件和上界').disabled"); await ev("window.fileMode='hang-ocr'"); await click('核实 OCR 文件和上界'); await click('开始识别'); await wait('window.fileRequests.length===3')
     await ev("document.querySelector('[aria-label=\"OCR file\"]').closest('details').open=false"); await wait("document.body.innerText.includes('已停止等待；识别可能继续并计费')"); await ev('window.finishOCR()')
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实音频和上界').disabled"); await ev("window.fileMode='hang-asr'"); await click('核实音频和上界'); await click('开始转写'); await wait('window.fileRequests.length===4')
     await ev("[...document.querySelector('[aria-label=\"Transcription file\"]').closest('details').querySelectorAll('button')].find(x=>x.textContent.trim()==='停止等待').click()"); await ev('window.finishASR()')
     if await ev("document.body.innerText.includes('mock transcript')"): raise RuntimeError('cancelled ASR result was committed')
     after_files=await ev("(async()=>await (await import('/byok-ledger.js')).inspect())()")
     if sorted(p['task'] for p in after_files['pending'] if p['task'] in ('ocr','asr'))!=['asr','asr','ocr','ocr']: raise RuntimeError('OCR or ASR reservation missing')
     await select('Transcription model','openai_transcribe'); await fill('Transcription API key','mock-openai-key'); await fill('Transcription prompt','domain context'); await fill('Transcription keywords','AC-42\nbilling'); await fill('Transcription languages','en,fr'); await fill('Transcription temperature','0.2')
     (one/'clip.mp3').write_bytes(b'mock-audio'); await set_file('Transcription file',one/'clip.mp3'); await wait("document.body.innerText.includes('音频已准备')")
     await click('开始转写'); await wait("document.body.innerText.includes('请先核实音频和费用上界')")
     if await ev("window.fileRequests.filter(x=>x.kind==='openai-asr').length!==0"): raise RuntimeError('unapproved OpenAI ASR sent')
     for label, changed, original in (('Transcription prompt','changed','domain context'), ('Transcription keywords','different','AC-42\nbilling'), ('Transcription languages','de','en,fr'), ('Transcription temperature','0.8','0.2')):
      await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实音频和上界').disabled"); await click('核实音频和上界'); await fill(label,changed); await click('开始转写')
      if await ev("window.fileRequests.filter(x=>x.kind==='openai-asr').length!==0"): raise RuntimeError('changed OpenAI option reused approval: '+label)
      await fill(label,original)
     await fill('Transcription keywords','invalid<keyword'); await click('开始转写'); await wait("document.body.innerText.includes('转写选项无效')")
     if await ev("window.fileRequests.filter(x=>x.kind==='openai-asr').length!==0"): raise RuntimeError('invalid OpenAI options sent')
     await fill('Transcription keywords','AC-42\nbilling'); await click('核实音频和上界'); await click('开始转写'); await wait("document.body.innerText.includes('OpenAI mock transcript')")
     if not await ev("window.fileRequests.some(x=>x.kind==='openai-asr' && x.name==='audio.mp3' && x.mime==='audio/mpeg' && x.content==='mock-audio' && x.model==='gpt-transcribe' && x.prompt==='domain context' && JSON.stringify(x.keywords)==='[\"AC-42\",\"billing\"]' && JSON.stringify(x.languages)==='[\"en\",\"fr\"]' && x.temperature==='0.2')"): raise RuntimeError('OpenAI multipart incorrect')
     if not await ev("document.body.innerText.includes('检测语言: en') && document.body.innerText.includes('供应商用量')"): raise RuntimeError('OpenAI transcript metadata missing')
     for ext in ('flac','mp4','mpeg','mpga','m4a','ogg','wav','webm'):
      (one/('clip.'+ext)).write_bytes(b'mock-audio'); await set_file('Transcription file',one/('clip.'+ext)); await wait("document.body.innerText.includes('音频已准备')"); await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实音频和上界').disabled"); await click('核实音频和上界'); await click('开始转写'); await wait("window.fileRequests.some(x=>x.kind==='openai-asr' && x.name==='audio."+ext+"')")
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实音频和上界').disabled"); await ev("window.fileMode='hang-openai'"); await click('核实音频和上界'); await click('开始转写'); await wait("window.fileRequests.filter(x=>x.kind==='openai-asr').length===10"); await ev("[...document.querySelector('[aria-label=\"Transcription file\"]').closest('details').querySelectorAll('button')].find(x=>x.textContent.trim()==='停止等待').click()"); await ev('window.finishOpenAI()')
     await wait("(async()=>((await (await import('/byok-ledger.js')).inspect()).pending.filter(p=>p.task==='asr').length===12))()")
     await ev(r'''(()=>{window.rtCalls=[];window.rtSignals=[];window.rtTrack={enabled:true,stop(){window.rtSignals.push('track-stopped')}};Object.defineProperty(navigator,'mediaDevices',{configurable:true,value:{getUserMedia:async()=>({getAudioTracks:()=>[window.rtTrack],getTracks:()=>[window.rtTrack]})}});window.RTCPeerConnection=class {constructor(){this.connectionState='new'} addTrack(){} createDataChannel(){return this.channel={readyState:'open',send(data){window.rtSignals.push(JSON.parse(data).type)},close(){this.readyState='closed'}}} async createOffer(){return {sdp:'mock-offer'}} async setLocalDescription(){} async setRemoteDescription(){setTimeout(()=>this.channel.onmessage({data:JSON.stringify({type:'response.output_audio_transcript.delta',delta:'mock realtime transcript'})}),0)} close(){this.connectionState='closed'}};const previous=window.fetch;window.fetch=async (url,options)=>{if(typeof url==='string' && url==='https://api.openai.com/v1/realtime/client_secrets'){window.rtCalls.push('secret');return new Response(JSON.stringify({value:'ek_mock'}),{status:200})}if(typeof url==='string' && url==='https://api.openai.com/v1/realtime/calls'){window.rtCalls.push('call');return new Response('mock-answer',{status:200})}return previous(url,options)}})()''')
     await fill('Realtime API key','mock-key'); await click('开始实时语音'); await wait("document.body.innerText.includes('请先配置实时语音费用上界')")
     if await ev('window.rtCalls.length!==0'): raise RuntimeError('unbudgeted realtime dispatched')
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='保存工具上界').disabled"); await select('Budget tool task','realtime'); await fill('Tool maximum','5000'); await click('保存工具上界')
     await wait("(async()=>((await (await import('/byok-ledger.js')).inspect()).tools||{}).realtime===5000)()")
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='开始实时语音').disabled"); await click('开始实时语音'); await wait("document.querySelector('[aria-label=\"Realtime transcript\"]').textContent.includes('mock realtime transcript')")
     if not await ev("window.rtCalls.join(',')==='secret,call'"): raise RuntimeError('realtime handshake failed')
     await click('静音')
     if await ev('window.rtTrack.enabled'): raise RuntimeError('realtime microphone was not muted')
     await click('打断回复')
     if not await ev("window.rtSignals.includes('response.cancel') && window.rtSignals.includes('output_audio_buffer.clear')"): raise RuntimeError('realtime interruption missing')
     await click('停止实时语音'); await wait("window.rtSignals.includes('track-stopped')")
     await wait("(async()=>((await (await import('/byok-ledger.js')).inspect()).pending.filter(p=>p.task==='realtime').length===1))()")
     await ev(r'''(()=>{window.speechRequests=[]; window.speechMode='ok'; window.WebSocket=class extends EventTarget {constructor(url,protocols){super();this.url=url;this.protocols=protocols;this.readyState=0;setTimeout(()=>{this.readyState=1;this.dispatchEvent(new Event('open'))},0)} send(value){let event=JSON.parse(value);if(event.event==='text')window.speechRequests.push({text:event.text,url:this.url});if(event.event==='finish_text' && window.speechMode==='ok')setTimeout(()=>{this.dispatchEvent(new MessageEvent('message',{data:new Uint8Array([0,0,1,0]).buffer}));this.dispatchEvent(new MessageEvent('message',{data:JSON.stringify({event:'finish',code:'success'})}))},0)} close(){this.readyState=3;this.dispatchEvent(new CloseEvent('close',{code:1000,wasClean:true}))}}})()''')
     await fill('Speech API key','mock-speech-key'); await click('朗读'); await wait("!!document.querySelector('[aria-label=\"Selected speech response\"]')"); await click('开始朗读'); await wait("document.body.innerText.includes('请先核实朗读内容和费用上界')")
     if await ev('window.speechRequests.length!==0'): raise RuntimeError('unapproved speech sent')
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='保存工具上界').disabled"); await click('核实朗读和上界'); await select('Speech voice','tide'); await click('开始朗读')
     if await ev('window.speechRequests.length!==0'): raise RuntimeError('changed voice reused approval')
     await click('核实朗读和上界'); await click('开始朗读'); await wait("window.speechRequests.length===1 && !!document.querySelector('#chat-speech-audio')")
     await click('朗读'); await ev("window.speechMode='hang'"); await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='保存工具上界').disabled"); await click('核实朗读和上界'); await click('开始朗读'); await wait('window.speechRequests.length===2')
     await ev("[...document.querySelector('[aria-label=\"Speech model\"]').closest('details').querySelectorAll('button')].find(x=>x.textContent.trim()==='停止').click()")
     await wait("(async()=>((await (await import('/byok-ledger.js')).inspect()).pending.filter(p=>p.task==='tts').length===2))()")
     await select('Chat storage mode','local'); await fill('Snapshot passphrase','a long local snapshot password 923!'); await fill('Confirm snapshot passphrase','a long local snapshot password 923!'); await click('准备加密快照')
     await wait("!![...document.querySelectorAll('a')].find(x=>x.download.endsWith('.bundle'))")
     await click('保存已准备的加密快照到本地'); await wait("document.body.innerText.includes('已保存加密本地快照')")
     await wait("document.querySelector('[aria-label=\"Local snapshot\"]').options.length===2")
     snapshot_id=await ev("document.querySelector('[aria-label=\"Local snapshot\"]').options[1].value")
     if not await ev("(async()=>{let f=document.createElement('iframe');f.style.display='none';document.body.append(f);let m=await f.contentWindow.eval(\"import('/local-snapshots.js')\");let found=JSON.parse(await m.list()).includes("+json.dumps(snapshot_id)+");f.remove();return found})()"): raise RuntimeError('local snapshot not visible in a fresh browser context')
     if not await ev("(async()=>{let m=await import('/local-snapshots.js'); let f=await m.load("+json.dumps(snapshot_id)+"); let b=new Uint8Array(await f.arrayBuffer()); return !new TextDecoder().decode(b).includes('memory mock answer')})()"): raise RuntimeError('local snapshot contained plaintext')
     await select('Local snapshot',snapshot_id); await fill('Snapshot passphrase','wrong password'); await click('恢复并替换当前对话'); await wait("document.body.innerText.includes('解密失败：口令、文件名或文件无效')")
     await fill('Snapshot passphrase','a long local snapshot password 923!'); await click('恢复并替换当前对话'); await fill('Message','changed while decrypting'); await wait("document.body.innerText.includes('对话或草稿已改变，未恢复')")
     if await ev("document.querySelector('[aria-label=Message]').value")!='changed while decrypting': raise RuntimeError('restore overwrote changed draft')
     await fill('Snapshot passphrase','a long local snapshot password 923!'); await click('恢复并替换当前对话'); await wait("document.body.innerText.includes('加密快照已导入')")
     if await ev("document.querySelector('[aria-label=\"Chat storage mode\"]').value")!='local': raise RuntimeError('restored snapshot did not use local mode')
     await click('选择删除本地快照');
     if not await ev("(async()=>JSON.parse(await (await import('/local-snapshots.js')).list()).includes("+json.dumps(snapshot_id)+"))()"): raise RuntimeError('local snapshot deleted before confirmation')
     await click('确认删除本地快照'); await wait("document.body.innerText.includes('本地快照已删除')"); await wait("document.querySelector('[aria-label=\"Local snapshot\"]').options.length===1")
     await click('+ 新对话'); await ev("document.querySelector('[aria-label=\"Conversation memory read\"]').click(); document.querySelector('[aria-label=\"Prompt memory read\"]').click()")
     await fill('Message','blueberries'); await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='确认文本模型和费用上界').disabled"); await click('确认文本模型和费用上界'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()")
     await wait('window.memoryRequests.length===3')
     if not await ev("JSON.stringify(window.memoryRequests[2]).includes('remember blueberries')"): raise RuntimeError('authorized transcript not retrieved into a new conversation')
     await wait("!document.querySelector('[aria-label=Message]').form.querySelector('button').disabled")
     await wait("document.querySelector('[aria-label=\"Indexed conversation\"]').options.length===2")
     indexed_conversation=await ev("document.querySelector('[aria-label=\"Indexed conversation\"]').options[1].value"); await select('Indexed conversation',indexed_conversation)
     indexed_message=await ev("[...document.querySelector('[aria-label=\"Indexed message\"]').options].find(o=>o.textContent.includes('remember blueberries')).value"); await select('Indexed message',indexed_message)
     await wait("document.querySelector('[aria-label=\"Indexed message text\"]').textContent.includes('remember blueberries')")
     await click('选择删除此消息索引'); await wait("!!document.querySelector('[aria-label=\"Pending transcript deletion\"]')")
     await click('确认删除索引'); await wait("document.body.innerText.includes('索引已删除，L1 已失效')")
     if await ev("[...document.querySelector('[aria-label=\"Indexed message\"]').options].some(o=>o.value==="+json.dumps(indexed_message)+")"): raise RuntimeError('transcript index was not removed')
     if not await ev("document.body.innerText.includes('memory mock answer')"): raise RuntimeError('deleting memory index changed the current chat')
     await select('Chat storage mode','local'); await fill('Dream interval','60'); await fill('Memory summary API key','mock-summary-key'); await fill('Memory snapshot passphrase','a long dream password 431!'); await fill('Confirm memory snapshot passphrase','a long dream password 431!')
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='启用定期总结').disabled"); await click('启用定期总结'); await wait("document.querySelector('[aria-label=\"Dream status\"]').textContent.includes('定期总结已启用')")
     await ev("window.originalNow=Date.now; Date.now=()=>window.originalNow()+61000; window.summaryMode='hang'")
     await wait('window.summaryRequests.length===4'); owner=await ev("(async()=>JSON.parse(await (await import('/dreaming.js')).list())[0])()")
     running=await ev("(async()=>JSON.parse(await (await import('/dreaming.js')).inspect("+json.dumps(owner)+")))()")
     if not running['run']: raise RuntimeError('dream run was not persisted')
     second=await ev("(async()=>{let f=document.createElement('iframe');document.body.append(f);let m=await f.contentWindow.eval(\"import('/dreaming.js')\");let result=await m.claim("+json.dumps(owner)+");f.remove();return result})()")
     if second: raise RuntimeError('second page claimed active dream')
     await ev('window.finishSummary()'); await wait("document.querySelector('[aria-label=\"Dream status\"]').textContent.includes('L1 已更新并加密保存')")
     await click('查看总结计划'); await wait("document.querySelector('[aria-label=\"Dream status\"]').textContent.includes('latest')")
     schedule=await ev("JSON.parse(document.querySelector('[aria-label=\"Dream status\"]').textContent.split('Schedule: ')[1])")
     if not schedule['latest'] or schedule['run'] is not None: raise RuntimeError('dream result not persisted')
     await click('停用定期总结'); await wait("document.querySelector('[aria-label=\"Dream status\"]').textContent.includes('定期总结已停用')"); await ev("Date.now=window.originalNow")
     await click('刷新自动总结快照'); await wait("document.querySelector('[aria-label=\"Dream snapshot owner\"]').options.length===2"); await select('Dream snapshot owner',owner)
     await fill('Memory snapshot passphrase','a long dream password 431!'); await click('恢复自动总结快照'); await wait("document.body.innerText.includes('记忆已解密，请确认替换')"); await click('丢弃待导入记忆')
     await select('Chat storage mode','temporary'); await click('准备加密记忆'); await wait("document.body.innerText.includes('临时对话不能导出记忆')")
     if await ev("[...document.querySelectorAll('a')].some(x=>x.textContent.trim()==='下载加密记忆')"): raise RuntimeError('temporary mode retained a memory download')
     await ev("document.querySelector('[aria-label=\"Conversation memory write\"]').click(); document.querySelector('[aria-label=\"Prompt memory write\"]').click()"); await fill('Message','remember secret'); await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='确认文本模型和费用上界').disabled"); await click('确认文本模型和费用上界'); await ev("document.querySelector('[aria-label=Message]').form.requestSubmit()")
     await wait("document.body.innerText.includes('临时对话不能写入记忆')")
     if await ev('window.toolRequests.length!==6'): raise RuntimeError('temporary conversation dispatched memory tools')
     await click('+ 新对话')
     if await ev("['Conversation memory read','Prompt memory read','Conversation memory write','Prompt memory write'].some(x=>document.querySelector('[aria-label=\"'+x+'\"]').checked)"): raise RuntimeError('new chat retained memory consent')
     await fill('Image API key','mock-image-key'); await fill('Image prompt','create a tiny cat'); await click('生成图片'); await wait("document.body.innerText.includes('请先核实图片输入和费用上界')")
     if await ev('window.imageRequests.length!==0'): raise RuntimeError('unapproved image was sent')
     await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实图片和上界').disabled"); await click('核实图片和上界'); await fill('Image prompt','changed cat'); await click('生成图片')
     if await ev('window.imageRequests.length!==0'): raise RuntimeError('stale image approval accepted')
     await click('核实图片和上界'); await click('生成图片'); await wait("document.body.innerText.includes('图片已加入对话')")
     if not await ev("window.imageRequests.length===1 && window.imageRequests[0].url.endsWith('/v1/images/generations') && window.imageRequests[0].body.prompt==='changed cat' && !![...document.querySelectorAll('a')].find(a=>a.textContent.trim()==='下载生成图片')"): raise RuntimeError('image generation output missing')
     image_file=Path(tmp)/'selected-image.png'; image_file.write_bytes(base64.b64decode('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Y9ZlWQAAAAASUVORK5CYII='))
     document=await cdp('DOM.getDocument'); root=document['root']['nodeId']; element=await cdp('DOM.querySelector',{'nodeId':root,'selector':'input[accept="image/png,image/jpeg,image/webp,image/gif"]'}); await cdp('DOM.setFileInputFiles',{'nodeId':element['nodeId'],'files':[str(image_file)]}); await wait("document.body.innerText.includes('selected-image.png')")
     await ev("document.querySelector('[aria-label=\"Edit draft images\"]').click()"); await fill('Image prompt','edit this image'); await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实图片和上界').disabled"); await click('核实图片和上界'); await click('生成图片'); await wait("window.imageRequests.length===2")
     if not await ev("window.imageRequests[1].url.endsWith('/v1/images/edits') && window.imageRequests[1].body.images[0].image_url.startsWith('data:image/png;base64,')"): raise RuntimeError('image edit input missing')
     await wait("document.body.innerText.includes('图片已加入对话')"); await ev("window.imageMode='hang'"); await fill('Image prompt','cancel image'); await wait("![...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='核实图片和上界').disabled"); await click('核实图片和上界'); await click('生成图片'); await wait('window.imageRequests.length===3'); await click('停止图片生成'); await ev('window.finishImage()')
     await wait("(async()=>((await (await import('/byok-ledger.js')).inspect()).pending.filter(p=>p.task==='image').length===3))()")
     await click('+ 新对话')
     await fill('Username','testuser'); await fill('Password','mock-password')
     await click('1. 验证密码')
     await wait("document.body.innerText.includes('请选择第二验证方式')")
     await fill('TOTP code','12345678'); await click('2. 使用 TOTP 登录')
     await wait("document.body.innerText.includes('已登录；')")
     await click('显示我的账户 ID'); await wait(f'document.body.innerText.includes({json.dumps(USER)})')
     await click('1. 获取用途和报价'); await wait("document.querySelector('[aria-label=\"Server usage\"] option')?.textContent.includes('Mock model')")
     await fill('Server message','hello test'); await click('2. 准备并检查分支'); await click('3. 确认发送')
     await wait("document.body.innerText.includes('mock provisional')")
     await wait("document.body.innerText.includes('mock answer')")
     await wait("document.querySelectorAll('math').length >= 2")
     if not await ev("!!document.querySelector('math mfrac') && !!document.querySelector('math msup')"): raise RuntimeError('LaTeX delimiters did not render as MathML')
     if not await ev("document.body.innerText.includes("+json.dumps(r'\(\unknowncommand{a_b}\)')+")"): raise RuntimeError('unsupported LaTeX source was not preserved')
     if await ev("document.body.innerText.includes('mock provisional')"): raise RuntimeError('provisional text persisted after completion')
     if await ev("!!document.querySelector('.remote-media-control audio, .remote-media-control video')"): raise RuntimeError('media loaded without user action')
     await click('加载音频'); await wait("document.querySelector('.remote-media-control audio')?.getAttribute('src')==='https://media.example.test/a.mp3'")
     await click('关闭媒体'); await wait("!document.querySelector('.remote-media-control audio')")
     await click('加载视频'); await wait("document.querySelector('.remote-media-control video')?.getAttribute('src')==='https://media.example.test/b.webm'")
     await click('关闭媒体'); await wait("!document.querySelector('.remote-media-control video')")
     if await ev("window.mdxExecuted || !!document.querySelector('.markdown audio, .markdown video')"): raise RuntimeError('raw MDX was executed')
     await ev("[...document.querySelectorAll('.remote-media-control')].find(x=>x.textContent.includes('mdx.mp3')).querySelector('button').click()")
     await wait("document.querySelector('.remote-media-control audio')?.getAttribute('src')==='https://media.example.test/mdx.mp3'")
     await click('关闭媒体'); await wait("!document.querySelector('.remote-media-control audio')")
     await ev("[...document.querySelectorAll('.remote-media-control')].find(x=>x.textContent.includes('mdx.webm')).querySelector('button').click()")
     await wait("document.querySelector('.remote-media-control video')?.getAttribute('src')==='https://media.example.test/mdx.webm'")
     await click('关闭媒体'); await wait("!document.querySelector('.remote-media-control video')")
     if state['calls']!=1: raise RuntimeError('successful generation not dispatched once')
     await click('1. 准备服务器快照'); await click('2. 确认保存')
     await wait("document.body.innerText.includes('快照已保存')")
     await click('1. 准备分享'); await click('2. 确认创建分享')
     await wait("!!document.querySelector('[aria-label=\"Share link\"]')")
     link=await ev("document.querySelector('[aria-label=\"Share link\"]').value")
     if link!=f'https://chat.apich.org/#share={TOKEN}': raise RuntimeError('share link mismatch')
     await click('刷新分享'); await wait("document.body.innerText.includes("+json.dumps(MANAGED_SHARE)+")")
     if state['share_revocations']!=0: raise RuntimeError('share revoked before selection')
     await ev("[...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='选择' && x.parentElement.innerText.includes("+json.dumps(MANAGED_SHARE)+")).click()")
     if state['share_revocations']!=0: raise RuntimeError('share revoked before confirmation')
     await click('确认撤销分享'); await wait("document.body.innerText.includes('分享已撤销')")
     if state['share_revocations']!=1 or await ev("document.body.innerText.includes("+json.dumps(MANAGED_SHARE)+")"): raise RuntimeError('share revocation failed')
     await ev("[...document.querySelectorAll('button')].find(x=>x.textContent.trim()==='选择' && x.parentElement.innerText.includes("+json.dumps(SHARE)+")).click()")
     await click('确认撤销分享'); await wait("!document.querySelector('[aria-label=\"Share link\"]')")
     if not state['original_revoked']: raise RuntimeError('current share was not revoked')
     await click('1. 准备分享'); await click('2. 确认创建分享'); await wait("!!document.querySelector('[aria-label=\"Share link\"]')")
     link=await ev("document.querySelector('[aria-label=\"Share link\"]').value")
     if link!=f'https://chat.apich.org/#share={TOKEN2}': raise RuntimeError('new share link mismatch')
     await fill('Server message','uncertain test'); await click('2. 准备并检查分支'); await click('3. 确认发送')
     await wait("document.body.innerText.includes('未发送、失败或结果未知')")
     if state['calls']!=2: raise RuntimeError('uncertain request not dispatched once')
     await click('2. 准备并检查分支'); await click('3. 确认发送')
     for _ in range(100):
      if state['checks']>=3: break
      await asyncio.sleep(.1)
     else: raise RuntimeError('retry did not check pending state')
     await wait("document.body.innerText.includes('未发送、失败或结果未知')")
     if state['calls']!=2: raise RuntimeError('unsettled prompt was dispatched again')
     await click('+ 新对话'); await fill('Server message','cancel test'); await click('2. 准备并检查分支'); await click('3. 确认发送')
     await wait("document.body.innerText.includes('mock provisional')"); await click('停止等待服务器流')
     await wait("document.body.innerText.includes('未发送、失败或结果未知')")
     if state['calls']!=3 or len(state['pending'])!=3: raise RuntimeError('cancelled request reservation missing')
     if await ev("document.body.innerText.includes('mock provisional') || document.body.innerText.includes('mock answer')"): raise RuntimeError('cancelled stream was written to chat')
     # Restore a snapshot with actual image bytes through the binary endpoint.
     def png_chunk(kind, data): return struct.pack('>I',len(data))+kind+data+struct.pack('>I',zlib.crc32(kind+data)&0xffffffff)
     image_bytes=b'\x89PNG\r\n\x1a\n'+png_chunk(b'IHDR',struct.pack('>IIBBBBB',1,1,8,6,0,0,0))+png_chunk(b'IDAT',zlib.compress(b'\x00\xff\x00\x00\xff'))+png_chunk(b'IEND',b'')
     assert await ev("(async()=>{let b=Uint8Array.from(atob("+json.dumps(base64.b64encode(image_bytes).decode())+"),c=>c.charCodeAt(0));let image=await createImageBitmap(new Blob([b],{type:'image/png'}));return image.width===1 && image.height===1})()")
     image_id=uuid.uuid4(); image_tree=json.loads(json.dumps(state['snapshot']))
     image_tree['conversation']['id']=str(uuid.uuid4())
     user_node=next(v for v in image_tree['conversation']['messages'].values() if v['role']=='user')
     user_node['content'].append({'type':'attachment','id':str(image_id),'media_type':'image/png','name':'fixture.png'})
     encoded=json.dumps(image_tree,separators=(',',':'),ensure_ascii=False).encode(); file_path=Path(tmp)/'server-image.chat'
     file_path.write_bytes(b'CHATBL01'+struct.pack('<I',len(encoded))+encoded+struct.pack('<I',1)+image_id.bytes+struct.pack('<I',len(image_bytes))+image_bytes)
     doc=await cdp('DOM.getDocument'); input_node=(await cdp('DOM.querySelector',{'nodeId':doc['root']['nodeId'],'selector':'input[accept=".chat,application/octet-stream"]'}))['nodeId']
     await cdp('DOM.setFileInputFiles',{'nodeId':input_node,'files':[str(file_path)]}); await wait("document.body.innerText.includes('对话和图片已导入')")
     await select('Chat storage mode','sync'); await click('1. 准备服务器快照'); await click('2. 确认保存'); await wait("document.body.innerText.includes('快照已保存')")
     if image_bytes not in state['bundle']: raise RuntimeError('image bytes missing from uploaded snapshot')
     await click('1. 准备分享'); await click('2. 确认创建分享'); await wait("document.querySelector('[aria-label=\"Share link\"]')?.value.includes('CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC')"); link=await ev("document.querySelector('[aria-label=\"Share link\"]').value")
     await click('+ 新对话'); await click('刷新服务器快照列表'); await wait("document.body.innerText.includes("+json.dumps(image_tree['conversation']['id'])+")")
     await click('读取'); await wait("document.body.innerText.includes('已读取，确认后替换当前对话和草稿')"); await click('确认替换并加载'); await wait("document.body.innerText.includes('服务器快照已加载')")
     upload_image=Path(tmp)/'server-input.png'; upload_image.write_bytes(image_bytes); await set_file('Server image',upload_image); await wait("document.body.innerText.includes('server-input.png')")
     await fill('Server message','describe this image'); await click('2. 准备并检查分支'); await click('3. 确认发送'); await wait("document.body.innerText.includes('server image answer')")
     if image_bytes not in state['image_generation']['bundle'] or state['image_generation']['meta']['leaf'] is None: raise RuntimeError('server image bytes or metadata missing')
     await click('准备对话文件'); await wait("!![...document.querySelectorAll('a')].find(x=>x.download==='chat-bundle.chat')")
     downloaded=await ev("(async()=>{let a=[...document.querySelectorAll('a')].find(x=>x.download==='chat-bundle.chat');return Array.from(new Uint8Array(await (await fetch(a.href)).arrayBuffer()))})()")
     if image_bytes not in bytes(downloaded): raise RuntimeError('downloaded snapshot did not restore image bytes')
     await click('退出登录'); await wait("document.body.innerText.includes('已退出')")
     if await ev("document.querySelector('[aria-label=\"Server usage\"]').options.length")!=0: raise RuntimeError('server quotations remained after logout')
     await cdp('Page.navigate',{'url':link})
     await wait("!!document.querySelector('[aria-label=\"Share token\"]') && !location.hash")
     if await ev("document.querySelector('[aria-label=\"Share token\"]').value")!=TOKEN3: raise RuntimeError('fragment token not loaded')
     await ev("document.querySelectorAll('details').forEach(e => e.open=true)")
     if state['opens']!=0: raise RuntimeError('share opened without user action')
     await click('1. 读取分享'); await wait("document.body.innerText.includes('分享已读取')")
     if state['opens']!=1: raise RuntimeError('share not fetched exactly once')
     await click('2. 确认替换并导入')
     await wait("document.body.innerText.includes('分享已作为新临时对话导入')")
     if await ev("document.querySelector('[aria-label=\"Chat storage mode\"]').value")!='temporary': raise RuntimeError('share import not temporary')
     await click('准备对话文件'); await wait("!![...document.querySelectorAll('a')].find(x=>x.download==='chat-bundle.chat')")
     downloaded=await ev("(async()=>{let a=[...document.querySelectorAll('a')].find(x=>x.download==='chat-bundle.chat');return Array.from(new Uint8Array(await (await fetch(a.href)).arrayBuffer()))})()")
     if image_bytes not in bytes(downloaded): raise RuntimeError('shared image bytes were not imported')
     print('PASS: periodic encrypted dreaming, encrypted local snapshots and memory, transcript memory retrieval and deletion, Markdown media controls, WebRTC realtime, image generation and editing, browser ledger concurrency and OCR/DeepSeek and OpenAI ASR/TTS budgets, catalog forms, mock TOTP enrollment and login, BYOK memory authorization, tool writes, summary and encrypted snapshots, stream preview, LaTeX math, cancellation, uncertain-outcome retry protection, logout, image snapshot sync, server image chat, share revocation and import')
  finally:
   try: os.killpg(chrome.pid,signal.SIGTERM)
   except ProcessLookupError: pass
   try: chrome.wait(timeout=5)
   except subprocess.TimeoutExpired: chrome.kill(); chrome.wait()
   try: os.killpg(chrome.pid,signal.SIGKILL)
   except ProcessLookupError: pass
   await runner.cleanup()

asyncio.run(main())
