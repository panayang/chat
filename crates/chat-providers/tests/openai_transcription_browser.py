"""Local Chrome test of the Wasm Fetch adapter; sends no real network request.

Build the Wasm example, run a wasm-bindgen version matching Cargo.lock, and pass
its output directory as argv[1]. Requires Google Chrome and Python 3.
"""
import functools, http.server, os, subprocess, sys, tempfile, threading
from pathlib import Path

root = Path(sys.argv[1]).resolve()
assert (root / 'transcription.js').is_file()
html = '''<!doctype html><meta charset="utf-8"><title>WAIT</title><script type="module">
const original = window.fetch;
window.fetch = async (input, ...rest) => {
  if (!(input instanceof Request) || input.url !== 'https://api.openai.com/v1/audio/transcriptions') return original(input, ...rest);
  const form = await input.clone().formData(); const file = form.get('file');
  const valid = input.method === 'POST' && input.credentials === 'omit' && input.redirect === 'error'
    && input.headers.get('Authorization') === 'Bearer test-key' && file.name === 'audio.wav'
    && file.type === 'audio/wav' && await file.text() === 'mock-audio'
    && form.get('model') === 'gpt-transcribe' && form.get('prompt') === 'domain'
    && JSON.stringify(form.getAll('keywords[]')) === JSON.stringify(['AC-42'])
    && JSON.stringify(form.getAll('languages[]')) === JSON.stringify(['en','fr'])
    && form.get('temperature') === '0.2';
  if (!valid) throw Error('unexpected request');
  return new Response(JSON.stringify({text:'mock transcript', languages:[{code:'en'}], usage:{type:'duration',seconds:1}}),{status:200,headers:{'Content-Type':'application/json'}});
};
try {
  const module = await import('./transcription.js'); await module.default();
  const output = await module.run_transcription();
  document.title = output === 'mock transcript' ? 'PASS' : 'FAIL output';
} catch(e) { document.title = 'FAIL ' + e; }
</script>'''
(root / 'index.html').write_text(html)
class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_): pass
handler = functools.partial(Quiet, directory=str(root))
server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), handler)
thread = threading.Thread(target=server.serve_forever, daemon=True); thread.start()
try:
    with tempfile.TemporaryDirectory(prefix='openai-transcription-browser-') as tmp:
        result = subprocess.run(['/usr/bin/google-chrome','--headless=new','--no-sandbox','--disable-gpu','--disable-background-networking','--no-proxy-server', f'--user-data-dir={tmp}', '--virtual-time-budget=15000','--dump-dom',f'http://127.0.0.1:{server.server_port}/'],capture_output=True,text=True,timeout=45,check=True)
        if '<title>PASS</title>' not in result.stdout: raise RuntimeError(result.stdout[-2000:])
        print('PASS: browser OpenAI transcription multipart, response and privacy settings')
finally:
    server.shutdown(); server.server_close()
