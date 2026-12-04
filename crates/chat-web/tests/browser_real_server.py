"""Isolated Chrome, software authenticator, disposable PostgreSQL and loopback Rust server.
A local HTTPS proxy rewrites Host and Origin for the development-only backend.
Never use real credentials, production keys, or this proxy in production.
"""
import asyncio, base64, hashlib, hmac, json, os, socket, ssl, struct, subprocess, tempfile, time, uuid
from pathlib import Path
from aiohttp import web, ClientSession, TCPConnector

ROOT=Path(__file__).resolve().parents[1] / 'dist'
BACKEND=None
state={'opens':0,'source':'127.0.0.1','pending_checks':0}
GATEWAY=os.environ.get('CHAT_RUN_GATEWAY_FIXTURE')=='1'

def free_port():
 s=socket.socket(); s.bind(('127.0.0.1',0)); p=s.getsockname()[1]; s.close(); return p

async def handler(req):
 p=req.path
 if p.startswith('/api/'):
  if p in ('/api/shares/open','/api/shares/open-bundle'): state['opens']+=1
  if p.startswith('/api/generation/pending/'): state['pending_checks']+=1
  headers={'Host':f'127.0.0.1:{BACKEND}'}
  for key in ('Authorization','Content-Type','X-Chat-Expected-Revision'):
   if key in req.headers: headers[key]=req.headers[key]
  if 'Origin' in req.headers: headers['Origin']=f'http://127.0.0.1:{BACKEND}'
  async with ClientSession(connector=TCPConnector(local_addr=(state['source'],0))) as client:
   async with client.request(req.method, f'http://127.0.0.1:{BACKEND}'+req.rel_url.path_qs, headers=headers, data=await req.read()) as upstream:
    if p=='/api/generate/stream' and upstream.status==200:
     stream=web.StreamResponse(status=200,headers={'Content-Type':upstream.headers.get('Content-Type','text/event-stream')}); await stream.prepare(req)
     async for chunk in upstream.content.iter_chunked(4096): await stream.write(chunk)
     await stream.write_eof(); return stream
    body=await upstream.read()
    response_headers={'Content-Type':upstream.headers.get('Content-Type','application/octet-stream')}
    if 'X-Chat-Revision' in upstream.headers: response_headers['X-Chat-Revision']=upstream.headers['X-Chat-Revision']
    return web.Response(status=upstream.status,body=body,headers=response_headers)
 target=(ROOT / (p.lstrip('/') or 'index.html')).resolve()
 if not target.is_relative_to(ROOT.resolve()) or not target.is_file(): return web.Response(status=404)
 return web.FileResponse(target)

async def main():
 global BACKEND
 with tempfile.TemporaryDirectory(prefix='chat-real-web-smoke-') as tmp:
  postgres='/usr/lib/postgresql/18/bin'
  server=Path(__file__).resolve().parents[3] / 'target/debug/chat-server'
  db=Path(tmp)/'db'; dbport=free_port(); BACKEND=free_port()
  subprocess.run([postgres+'/initdb','-D',str(db),'-U','postgres','-A','trust','--no-locale'],check=True,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
  subprocess.run([postgres+'/pg_ctl','-D',str(db),'-l',str(Path(tmp)/'postgres.log'),'-o',f'-h 127.0.0.1 -p {dbport} -k {tmp}','-w','start'],check=True,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
  dbname='chat_browser_fixture' if GATEWAY else 'postgres'
  if GATEWAY: subprocess.run([postgres+'/createdb','-h','127.0.0.1','-p',str(dbport),'-U','postgres',dbname],check=True,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
  env=os.environ.copy()
  for key in ('CHAT_GATEWAY_ENABLED','CHAT_GATEWAY_ROUTES_PATH','CHAT_PASSWORD_BLOCKLIST_PATH'): env.pop(key,None)
  env.update({'CHAT_DATABASE_URL':f'postgresql://postgres@127.0.0.1:{dbport}/{dbname}','CHAT_TOTP_KEY_BASE64':base64.b64encode(bytes([31])*32).decode(),'CHAT_DATA_KEY_BASE64':base64.b64encode(bytes([32])*32).decode(),'CHAT_DEV_MODE':'1','CHAT_DEV_PASSKEYS':'1','CHAT_PORT':str(BACKEND)})
  backend=None
  try:
   subprocess.run([str(server),'migrate'],env=env,check=True,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
   invite=subprocess.check_output([str(server),'invite'],env=env,stderr=subprocess.DEVNULL,text=True).strip()
   invite_recipient=subprocess.check_output([str(server),'invite'],env=env,stderr=subprocess.DEVNULL,text=True).strip()
   invite_outsider=subprocess.check_output([str(server),'invite'],env=env,stderr=subprocess.DEVNULL,text=True).strip()
   if GATEWAY:
    env['CHAT_BROWSER_TEST_FIXTURE']='1'
    backend=subprocess.Popen([str(server.parent/'examples/browser_fixture')],env=env,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
   else:
    backend=subprocess.Popen([str(server),'serve'],env=env,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
   recipient_id,recipient_secret=await make_recipient(invite_recipient,'recipient_user','127.0.0.2')
   _,outsider_secret=await make_recipient(invite_outsider,'outsider_user','127.0.0.3')
   await exercise(tmp,invite,recipient_id,recipient_secret,outsider_secret,server,env)
  finally:
   if backend is not None:
    backend.terminate()
    try: backend.wait(timeout=5)
    except subprocess.TimeoutExpired: backend.kill(); backend.wait()
   subprocess.run([postgres+'/pg_ctl','-D',str(db),'-m','immediate','-w','stop'],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)

def totp(secret, counter):
 digest=hmac.new(secret,struct.pack('>Q',counter),hashlib.sha512).digest()
 offset=digest[-1] & 15
 value=(int.from_bytes(digest[offset:offset+4],'big') & 0x7fffffff) % 100_000_000
 return f'{value:08d}'

async def make_recipient(invite, username, source):
 base=f'http://127.0.0.1:{BACKEND}'
 connector=TCPConnector(local_addr=(source,0))
 async with ClientSession(connector=connector) as client:
  for _ in range(100):
   try:
    async with client.get(base+'/health') as response:
     if response.status==200: break
   except OSError: pass
   await asyncio.sleep(.1)
  else: raise RuntimeError('development server did not start')
  async def post(path,body):
   async with client.post(base+path,json=body) as response:
    if response.status not in (200,204): raise RuntimeError(f'recipient setup failed: {path} ({response.status})')
    return await response.json() if response.status==200 else None
  account=await post('/api/register',{'invite':invite,'username':username,'password':'A strong, unique password 912!'})
  enrolled={'user_id':account['user_id'],'enrollment_token':account['enrollment_token']}
  result=await post('/api/mfa/totp/start',enrolled)
  if (result['algorithm'],result['digits'],result['period'])!=('SHA512',8,30): raise RuntimeError('unexpected TOTP parameters')
  encoded=result['secret_base32']; secret=base64.b32decode(encoded+'='*((-len(encoded))%8))
  await post('/api/mfa/totp/confirm',{**enrolled,'code':totp(secret,int(time.time())//30-1)})
  return account['user_id'],secret

async def outsider_open(secret, share_token):
 base=f'http://127.0.0.1:{BACKEND}'
 async with ClientSession(connector=TCPConnector(local_addr=('127.0.0.3',0))) as client:
  async with client.post(base+'/api/login/password',json={'username':'outsider_user','password':'A strong, unique password 912!'}) as response:
   if response.status!=200: raise RuntimeError('outsider password login failed')
   challenge=(await response.json())['challenge']
  async with client.post(base+'/api/login/totp',json={'challenge':challenge,'code':totp(secret,int(time.time())//30+1),'device_label':'outsider test'}) as response:
   if response.status!=200: raise RuntimeError('outsider TOTP login failed')
   token=(await response.json())['session_token']
  async with client.post(base+'/api/shares/open',json={'token':share_token},headers={'Authorization':'Bearer '+token}) as response:
   return response.status

async def exercise(tmp, invite, recipient_id, recipient_secret, outsider_secret, server, env):
  cert=Path(tmp)/'cert.pem'; key=Path(tmp)/'key.pem'
  subprocess.run(['openssl','req','-x509','-newkey','rsa:2048','-nodes','-keyout',str(key),'-out',str(cert),'-days','1','-subj','/CN=chat.apich.org','-addext','subjectAltName=DNS:chat.apich.org'],check=True,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
  ctx=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); ctx.load_cert_chain(cert,key)
  app=web.Application(client_max_size=20*1024*1024); app.router.add_route('*','/{tail:.*}',handler)
  runner=web.AppRunner(app,access_log=None); await runner.setup()
  port=free_port(); await web.TCPSite(runner,'127.0.0.1',port,ssl_context=ctx).start()
  debug=free_port()
  chrome=subprocess.Popen(['/usr/bin/google-chrome','--headless=new','--no-sandbox','--disable-gpu','--disable-background-networking','--no-proxy-server','--ignore-certificate-errors',f'--host-resolver-rules=MAP chat.apich.org:443 127.0.0.1:{port}, MAP * ~NOTFOUND',f'--remote-debugging-port={debug}',f'--user-data-dir={tmp}/chrome','https://chat.apich.org/'],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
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
     async def click(text):
      script=f'''(()=>{{let e=[...document.querySelectorAll('button')].find(x=>!x.disabled && x.textContent.trim()==={json.dumps(text,ensure_ascii=False)}); if(!e || e.disabled) return false; e.click(); return true}})()'''
      if not await ev(script): raise RuntimeError('button missing or disabled: '+text)
     await cdp('Runtime.enable'); await cdp('Log.enable'); await cdp('Page.reload')
     try: await wait("!!document.querySelector('[aria-label=Username]')")
     except Exception:
      print('BROWSER EVENTS',json.dumps(browser_events)[-6000:]); raise
     await ev("document.querySelectorAll('details').forEach(e => e.open=true)")
     # Chrome's virtual CTAP2 authenticator exercises real browser WebAuthn APIs.
     await cdp('WebAuthn.enable')
     authenticator=(await cdp('WebAuthn.addVirtualAuthenticator',{'options':{'protocol':'ctap2','transport':'usb','hasResidentKey':True,'hasUserVerification':True,'isUserVerified':True,'automaticPresenceSimulation':True}}))['authenticatorId']
     async def trusted_click(text):
      rect=await ev(f"""(()=>{{let e=[...document.querySelectorAll('button')].find(x=>!x.disabled && x.textContent.trim()==={json.dumps(text,ensure_ascii=False)}); if(!e || e.disabled) return null; e.scrollIntoView({{block:'center'}}); let r=e.getBoundingClientRect(); return {{x:r.x+r.width/2,y:r.y+r.height/2}}}})()""")
      if not rect: raise RuntimeError('missing or disabled button: '+text)
      await cdp('Input.dispatchMouseEvent',{'type':'mousePressed','button':'left','clickCount':1,**rect})
      await cdp('Input.dispatchMouseEvent',{'type':'mouseReleased','button':'left','clickCount':1,**rect})
     password='A strong, unique password 912!'
     await fill('New username','browser_user'); await fill('Invite code',invite); await fill('New password',password); await fill('Confirm password',password)
     await click('1. 使用邀请码注册'); await wait("document.body.innerText.includes('账户待激活')")
     await click('2. 准备 Passkey'); await wait("document.body.innerText.includes('请点击创建 Passkey')")
     await trusted_click('3. 创建并绑定 Passkey'); await wait("document.body.innerText.includes('Passkey 已绑定')")
     await fill('Username','browser_user'); await fill('Password',password); await click('1. 验证密码')
     await wait("document.body.innerText.includes('请选择第二验证方式')")
     await click('2. 准备 Passkey'); await wait("document.body.innerText.includes('请点击验证 Passkey')")
     await trusted_click('3. 验证 Passkey'); await wait("document.body.innerText.includes('已登录；')")
     await click('显示我的账户 ID'); await wait("document.body.innerText.includes('账户 ID：')")
     await click('刷新 Passkey')
     await wait("!![...document.querySelectorAll('details')].find(x=>x.querySelector('summary')?.textContent.includes('Passkey 管理'))?.innerText.match(/[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}/)")
     original_key=await ev("[...document.querySelectorAll('details')].find(x=>x.querySelector('summary')?.textContent.includes('Passkey 管理')).innerText.match(/[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}/)[0]")
     await fill('New passkey label','Backup device'); await click('1. 准备添加 Passkey')
     await wait("document.body.innerText.includes('请验证已有 Passkey')"); await trusted_click('2. 验证已有 Passkey')
     await wait("document.body.innerText.includes('请创建新 Passkey')")
     await cdp('WebAuthn.removeVirtualAuthenticator',{'authenticatorId':authenticator})
     await cdp('WebAuthn.addVirtualAuthenticator',{'options':{'protocol':'ctap2','transport':'usb','hasResidentKey':True,'hasUserVerification':True,'isUserVerified':True,'automaticPresenceSimulation':True}})
     await trusted_click('3. 创建新 Passkey'); await wait("document.body.innerText.includes('Passkey 已添加')")
     await click('刷新 Passkey'); await wait("document.body.innerText.includes('Backup device')")
     selected=await ev("(()=>{let e=[...document.querySelectorAll('details')].find(x=>x.querySelector('summary')?.textContent.includes('Passkey 管理')); let row=[...e.querySelectorAll('div')].find(x=>x.textContent.includes("+json.dumps(original_key)+") && x.querySelector('button')); if (!row) return false; row.querySelector('button').click(); return true})()")
     if not selected: raise RuntimeError('original passkey missing from list')
     await click('准备撤销 Passkey'); await wait("document.body.innerText.includes('请确认并验证 Passkey 以撤销所选凭据')")
     await trusted_click('确认验证并撤销'); await wait("document.body.innerText.includes('Passkey 已撤销')")
     await click('刷新 Passkey'); await wait("document.body.innerText.includes('Backup device')")
     if await ev("[...document.querySelectorAll('details')].find(x=>x.querySelector('summary')?.textContent.includes('Passkey 管理')).innerText.includes("+json.dumps(original_key)+")"): raise RuntimeError('revoked key remains active')
     selected=await ev("(()=>{let e=[...document.querySelectorAll('details')].find(x=>x.querySelector('summary')?.textContent.includes('Passkey 管理')); let row=[...e.querySelectorAll('div')].find(x=>x.textContent.includes('Backup device') && x.querySelector('button')); if (!row) return false; row.querySelector('button').click(); return true})()")
     if not selected: raise RuntimeError('backup passkey missing from list')
     await click('准备撤销 Passkey'); await wait("document.body.innerText.includes('请确认并验证 Passkey 以撤销所选凭据')")
     await trusted_click('确认验证并撤销'); await wait("document.body.innerText.includes('最后一个验证方式不可撤销')")
     await click('刷新 Passkey'); await wait("document.body.innerText.includes('Backup device')")
     await click('刷新安全事件'); await wait("document.querySelector('#security-events').innerText.includes('撤销 Passkey')")
     if GATEWAY:
      user_id=await ev("document.body.innerText.match(/账户 ID：\\s*([0-9a-f-]{36})/)[1]")
      subprocess.run([str(server),'budget-service','10000'],env=env,check=True,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
      subprocess.run([str(server),'budget-user',user_id,'10000'],env=env,check=True,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
      state['source']='127.0.0.5'  # Simulate this client changing loopback network addresses.
      await click('1. 获取用途和报价'); await wait("document.querySelector('[aria-label=\"Server usage\"] option')?.textContent.includes('GPT-6.2 Astra')")
      await fill('Server message','hello fixture'); await click('2. 准备并检查分支'); await click('3. 确认发送')
      await wait("document.body.innerText.includes('fixture provisional')")
      await wait("document.body.innerText.includes('fixture answer')")
      if await ev("document.body.innerText.includes('fixture provisional')"): raise RuntimeError('provisional text persisted after completion')
      await fill('Server message','uncertain test'); await click('2. 准备并检查分支'); await click('3. 确认发送')
      await wait("document.body.innerText.includes('未发送、失败或结果未知')")
      def reservation_count():
       return int(subprocess.check_output(['/usr/bin/psql',env['CHAT_DATABASE_URL'],'-Atc',"SELECT count(*) FROM budget_reservations WHERE state IN ('reserved','in_flight')"],text=True).strip())
      if reservation_count()!=2: raise RuntimeError('expected two durable reservations')
      await click('2. 准备并检查分支'); await click('3. 确认发送')
      for _ in range(100):
       if state['pending_checks']>=3: break
       await asyncio.sleep(.1)
      else: raise RuntimeError('unsettled retry did not check pending state')
      await wait("document.body.innerText.includes('未发送、失败或结果未知')")
      if reservation_count()!=2: raise RuntimeError('retry created another reservation')
      uuid.UUID(user_id)
      q="SELECT count(*) FROM budget_accounts WHERE account_id IN ('service','user:"+user_id+"') AND reserved_microusd=1000"
      balances=int(subprocess.check_output(['/usr/bin/psql',env['CHAT_DATABASE_URL'],'-Atc',q],text=True).strip())
      if balances!=2: raise RuntimeError('service and user reservations do not agree')
      await click('刷新服务和用户额度'); await wait("document.body.innerText.includes('已预留 1000 微美元')")
      await click('查询未结算请求'); await wait("document.body.innerText.includes('in_flight')")
     await click('1. 准备服务器快照'); await click('2. 确认保存'); await wait("document.body.innerText.includes('快照已保存')")
     await click('1. 准备分享'); await click('2. 确认创建分享'); await wait("!!document.querySelector('[aria-label=\"Share link\"]')")
     public_link=await ev("document.querySelector('[aria-label=\"Share link\"]').value")
     if not public_link.startswith('https://chat.apich.org/#share='): raise RuntimeError('public link mismatch')
     user_id=await ev("document.body.innerText.match(/账户 ID：\\s*([0-9a-f-]{36})/)[1]")
     if user_id==recipient_id: raise RuntimeError('recipient must be a distinct account')
     await fill('Private recipient account ID',recipient_id)
     await click('1. 准备分享'); await click('2. 确认创建分享'); await wait("!!document.querySelector('[aria-label=\"Share link\"]')")
     private_link=await ev("document.querySelector('[aria-label=\"Share link\"]').value")
     if not private_link.endswith('&private=1'): raise RuntimeError('private link mismatch')
     private_token=private_link.split('#share=',1)[1].split('&',1)[0]
     status=await ev("fetch('/api/shares/open', {method:'POST',credentials:'omit',headers:{'Content-Type':'application/json'},body:JSON.stringify({token:"+json.dumps(private_token)+"})}).then(r=>r.status)")
     if status!=404: raise RuntimeError('private share was accessible anonymously')
     if await outsider_open(outsider_secret,private_token)!=404: raise RuntimeError('private share was accessible to an unrelated account')
     await cdp('Page.navigate',{'url':public_link})
     await wait("!!document.querySelector('[aria-label=\"Share token\"]') && !location.hash")
     if not await ev("document.querySelector('[aria-label=\"Share token\"]').value"): raise RuntimeError('fragment token not loaded')
     if state['opens']!=1: raise RuntimeError('public share opened without user action')
     await click('1. 读取分享'); await wait("document.body.innerText.includes('分享已读取')")
     if state['opens']!=2: raise RuntimeError('public share not fetched exactly once')
     await cdp('Page.navigate',{'url':private_link})
     await wait("!!document.querySelector('[aria-label=\"Share token\"]') && !location.hash && document.querySelector('[aria-label=\"Share token\"]').value !== ''")
     if not await ev("document.querySelector('#open-share input[type=checkbox]').checked"): raise RuntimeError('private share not selected')
     await click('1. 读取分享'); await wait("document.body.innerText.includes('分享已读取')")
     if state['opens']!=3: raise RuntimeError('private share not fetched exactly once')
     await click('退出登录'); await wait("document.body.innerText.includes('已退出')")
     state['source']='127.0.0.4'  # Simulate the recipient using a separate loopback client.
     await fill('Username','recipient_user'); await fill('Password',password); await click('1. 验证密码')
     await wait("document.body.innerText.includes('请选择第二验证方式')")
     login_code=totp(recipient_secret,int(time.time())//30)
     await fill('TOTP code',login_code); await click('2. 使用 TOTP 登录')
     await wait("document.body.innerText.includes('已登录；')")
     if await ev("document.querySelector('#security-events').innerText.includes('撤销 Passkey')"): raise RuntimeError('previous account security events remained visible')
     await click('刷新安全事件'); await wait("document.querySelector('#security-events').innerText.includes('启用 TOTP')")
     await fill('New passkey label','Recipient device'); await fill('Passkey management TOTP',login_code)
     await click('使用 TOTP 准备添加'); await wait("document.body.innerText.includes('准备失败或结果未知；验证码可能已使用')")
     added_counter=int(time.time())//30+1
     await fill('Passkey management TOTP',totp(recipient_secret,added_counter)); await click('使用 TOTP 准备添加')
     await wait("document.body.innerText.includes('请创建新 Passkey')"); await trusted_click('3. 创建新 Passkey')
     await wait("document.body.innerText.includes('Passkey 已添加')"); await click('刷新 Passkey'); await wait("document.body.innerText.includes('Recipient device')")
     selected=await ev("(()=>{let e=[...document.querySelectorAll('details')].find(x=>x.querySelector('summary')?.textContent.includes('Passkey 管理')); let row=[...e.querySelectorAll('div')].find(x=>x.textContent.includes('Recipient device') && x.querySelector('button')); if (!row) return false; row.querySelector('button').click(); return true})()")
     if not selected: raise RuntimeError('recipient key missing')
     await fill('Passkey management TOTP',totp(recipient_secret,added_counter)); await click('使用 TOTP 确认撤销')
     await wait("document.body.innerText.includes('撤销失败或结果未知，请刷新；验证码可能已使用')")
     await click('刷新 Passkey'); await wait("document.body.innerText.includes('Recipient device')")
     selected=await ev("(()=>{let e=[...document.querySelectorAll('details')].find(x=>x.querySelector('summary')?.textContent.includes('Passkey 管理')); let row=[...e.querySelectorAll('div')].find(x=>x.textContent.includes('Recipient device') && x.querySelector('button')); if (!row) return false; row.querySelector('button').click(); return true})()")
     if not selected: raise RuntimeError('recipient key missing after replay rejection')
     while int(time.time())//30+1 <= added_counter: await asyncio.sleep(.2)
     await fill('Passkey management TOTP',totp(recipient_secret,int(time.time())//30+1)); await click('使用 TOTP 确认撤销')
     await wait("document.body.innerText.includes('Passkey 已撤销，请刷新列表')")
     await cdp('Page.navigate',{'url':private_link})
     await wait("!!document.querySelector('[aria-label=\"Share token\"]') && !location.hash && document.querySelector('[aria-label=\"Share token\"]').value !== ''")
     await click('1. 读取分享'); await wait("document.body.innerText.includes('分享已读取')")
     if state['opens']!=4: raise RuntimeError('designated recipient could not read private share')
     await click('2. 确认替换并导入'); await wait("document.body.innerText.includes('分享已作为新临时对话导入')")
     if await ev("document.querySelector('[aria-label=\"Chat storage mode\"]').value")!='temporary': raise RuntimeError('share import not temporary')
     print('PASS: local Rust API + PostgreSQL, virtual authenticators, account isolation and sharing'+(', fake-provider budget reservations and retry protection' if GATEWAY else ''))
  finally:
   chrome.terminate()
   try: chrome.wait(timeout=5)
   except subprocess.TimeoutExpired: chrome.kill(); chrome.wait()
   await runner.cleanup()

asyncio.run(main())
