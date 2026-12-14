import {connect,swarm,nativeSwarm} from './kernel.js'
import {saveOsState,clearOsState,exportSnapshot,importSnapshot} from './opfs.js'
import {demo} from './demo_repo.js'

const $ = id=>document.getElementById(id)
const show = (id,value)=>$(id).textContent=value
const code=$('code'), form=$('settings'), fields=form.elements
const defaults={provider:'OpenAI compatible',baseUrl:'http://localhost:8080/v1',model:'',
  concurrency:4,apiKey:'',theme:'Obsidian',bridge:'',repo:'',task:'Cap each batch at 48 pending jobs.'}
let rpc,host,config,path='',saved='',agents=200,busy=false,writes=Promise.resolve()
function notice(message,error=false) {
  show('notice',message)
  $('notice').className=error?'error':''
}
function log(text,error=false) {
  const line=document.createElement('div')
  line.textContent=String(text).trimEnd()
  if(error) line.className='error'
  $('output').append(line)
  $('output').scrollTop=$('output').scrollHeight
}
function fail(e) {
  notice(e.message,true)
  log(e.message,true)
}
const on=(id,event,action)=>$(id).addEventListener(event,async e=>{
  e.preventDefault()
  try {await action(e)} catch(err){fail(err)}
})
const click=(id,action)=>on(id,'click',action)
const ms=n=>n==null?'—':n.toFixed(2)+' ms'
function storage(info) {
  show('storage',info.backend+' '+info.bytes.toLocaleString()+' B')
  $('mode').options[0].textContent='Browser WASM ('+info.backend+')'
}
function persist() {
  const {files}=rpc({op:'fs_export'})
  const current={...config}
  writes=writes.catch(()=>{}).then(()=>saveOsState(files,current)).then(storage)
  return writes
}
function status() {
  const state=rpc({op:'status'})
  show('epoch',state.epoch)
  show('files',state.base_files)
  show('active',state.active_workspaces)
}
function item(container,type,label,action,selected=false) {
  const button=document.createElement('button')
  button.textContent=button.title=label
  button.dataset.type=type
  button.classList.toggle('selected',selected)
  button.onclick=()=>{try{action()}catch(e){fail(e)}}
  container.append(button)
}
function tree() {
  const pattern=$('search').value
  const matches=pattern?rpc({op:'search',pattern,literal:true,max_results:100}).matches:
    rpc({op:'fs_list'}).map(path=>({path}))
  $('tree').replaceChildren()
  show('count',matches.length)
  for(const hit of matches) {
    const file=hit.path
    item($('tree'),file.split('.').pop().toUpperCase(),file+(hit.line?' · '+hit.line:''),
      ()=>openFile(file,hit.line),file===path)
  }
  if(!matches.length) show('tree','  No matches')
}
function jump(line=1,end=line) {
  const lines=code.value.split('\n')
  const from=lines.slice(0,line-1).join('\n').length+(line>1?1:0)
  code.focus({preventScroll:true})
  code.setSelectionRange(from,lines.slice(0,end).join('\n').length)
  code.scrollTop=Math.max(0,line-3)*parseFloat(getComputedStyle(code).lineHeight)
  code.scrollLeft=0
  cursor()
}
function symbols() {
  $('symbols').replaceChildren()
  const list=path?rpc({op:'symbols',path}):[]
  show('symbolCount',list.length)
  for(const s of list) item($('symbols'),s.kind==='function'?'fn':s.kind.slice(0,2),s.name,()=>jump(s.start_line,s.end_line))
}
function openFile(file,line) {
  if (busy || (saved!==code.value && !confirm('Discard unsaved edits?'))) return
  const text=file?rpc({op:'file_read',path:file}).content:''
  path=file
  show('path',file || 'Empty repository')
  saved=code.value=text
  code.readOnly=!file
  code.scrollTop=code.scrollLeft=0
  code.setSelectionRange(0,0)
  highlight(); symbols(); tree()
  if(line) jump(line)
}
function cursor() {
  const left=code.value.slice(0,code.selectionStart)
  show('cursor','Ln '+left.split('\n').length+'   Col '+(left.length-left.lastIndexOf('\n')))
}
function sync() {
  $('gutter').scrollTop=$('highlight').scrollTop=code.scrollTop
  $('highlight').scrollLeft=code.scrollLeft
}
function highlight() {
  const lines=code.value.split('\n').length
  show('line',lines+' lines')
  show('gutter',Array.from({length:lines},(_,i)=>i+1).join('\n')+'\n ')
  const tokens=/(\/\/[^\n]*)|("(?:[^"\\]|\\.)*")|\b(pub|fn|let|struct|enum|use|impl|if|else|return|mut|match|async|await)\b|(\b\w+(?=\())|(\b\d+\b)|(\b(?:[A-Z]\w*|u64|usize|bool)\b)/g
  const escaped=code.value.replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;')
  $('highlight').innerHTML=escaped.replace(tokens,(token,...groups)=>{
    const cls=['comment','str','kw','fn','num','type'][groups.slice(0,6).findIndex(Boolean)]
    return '<span class="'+cls+'">'+token+'</span>'
  })+'\n '
  $('save').disabled=busy || code.value===saved
  cursor();sync()
}
on('search','input',tree)
on('code','input',highlight)
code.onscroll=sync
code.onselectionchange=cursor
click('save',async()=>{
  const content=code.value, file=path
  rpc({op:'file_write',path,content})
  symbols(); tree(); status()
  await persist()
  if(path===file && code.value===content) saved=content
  highlight(); notice('Saved to browser storage')
})
document.addEventListener('keydown',e=>{
  if ((e.metaKey||e.ctrlKey) && e.key==='s') {e.preventDefault();$('save').click()}
})
click('clear',()=>$('output').replaceChildren())
on('shell','submit',async()=>{
  const command=$('command').value.trim()
  if(!command || busy) return
  $('command').value=''
  log('$ '+command)
  const [cmd,...args]=command.split(/\s+/)
  if(host && ['status','ws'].includes(cmd)) return log(JSON.stringify(await host.rpc({op:cmd==='ws'?'workspace_list':'status'}),null,2))
  if(cmd==='symbols') return log(rpc({op:'symbols',path:args.join(' ')||path}).map(s=>s.start_line+'  '+s.name).join('\n')||'No symbols')
  if(cmd==='ws') return log(JSON.stringify(rpc({op:'ws_list'}),null,2))
  if(cmd==='rm' && (saved!==code.value || !confirm('Remove '+args.join(' ')+' from browser storage?'))) return
  const result=rpc({op:'shell',command})
  log(result.stdout||result.stderr,result.exit_code!==0)
  if(cmd==='help') log('symbols [path]   ws')
  if(cmd==='rm' && !result.exit_code) {
    const files=rpc({op:'fs_list'})
    openFile(files.includes(path)?path:files[0]);status();await persist()
  }
})

function estimate() {
  const n=Math.max(1,Number(fields.concurrency.value))
  const turns=host?4:1
  const requests=agents*turns
  const seconds=turns*Math.ceil(agents/n)*2
  show('estimate',(host?'Up to ':'')+requests+' requests. At 2 seconds and $0.001 per request, about '+
    seconds+' seconds and $'+(requests/1000).toFixed(2)+'. Actual rates vary. '+
    (host?'Runs in host memory.':'Sends one worker function per request and commits edits locally.'))
}
function grid() {
  $('grid').replaceChildren(...Array.from({length:agents},()=>document.createElement('i')))
  draw([],{})
  estimate()
}
function draw(jobs,stats) {
  const counts={searching:0,editing:0}
  jobs.forEach((job,i)=>{
    const cell=$('grid').children[i]
    if(cell.className!==job.state) {
      cell.className=job.state
      cell.title='Agent '+(i+1)+' · '+job.state
    }
    if(job.state in counts) counts[job.state]++
  })
  for(const key of ['spawned','committed','merged','conflicts','searching','editing']) show(key,stats[key]??counts[key]??0)
  for(const key of ['spawn','work','commit','total']) show(key,ms(stats[key]))
  if(rpc) status()
}
for(const button of $('choices').children) button.onclick=()=>{
  agents=Number(button.textContent)
  for(const b of $('choices').children) b.setAttribute('aria-pressed',String(b===button))
  grid();show('phase','Ready')
}
function lock(value) {
  busy=value
  for(const el of document.querySelectorAll('button,select,input,textarea')) el.disabled=value
  $('save').disabled=value || code.value===saved
}
async function run(live) {
  if(busy) return
  if(saved!==code.value) throw Error('Save edits before running a swarm')
  if(live) {
    if(!form.reportValidity()) return
    readSettings()
    if(!config.model.trim()) throw Error('Enter a model ID')
    if(host && (new URL(config.bridge || location.origin)).origin!==host.origin) throw Error('Reconnect to the changed bridge URL first')
    if(host && !config.repo) throw Error('Enter a host repository')
    if(!confirm(host?'Send the task, model settings and API key to '+host.origin+' for '+agents+' native agents?':
      'Send '+agents+' worker functions to '+config.baseUrl+' and commit the returned edits?')) return
  }
  grid();lock(true);show('phase','Running')
  try {
    if(live) await persist()
    if(live && host) {
      const result=await nativeSwarm(host,agents,config,config.task)
      draw([],{spawned:agents,committed:result.committed_agents,merged:result.auto_merged_files,
        conflicts:result.conflicted_agents,total:result.total_ms,spawn:result.spawn_vws_ms})
      log(JSON.stringify(result,null,2))
      notice(result.completed+' completed · '+result.failed+' failed on host')
    } else {
      const stats=await swarm(rpc,agents,draw,persist,live?config:null)
      const message=stats.committed+' committed · '+stats.merged+' auto-merged · '+stats.conflicts+' conflicts · '+ms(stats.total)
      log(message);notice(message)
    }
    show('phase','Complete')
  } catch(e) {show('phase','Stopped');throw e}
  finally {lock(false);status();openFile(path)}
}
click('run',()=>run(false))
click('launch',()=>run(true))
function readSettings() {
  Object.assign(config,Object.fromEntries(new FormData(form)),{concurrency:Number(fields.concurrency.value)})
}
async function settings() {
  readSettings()
  await persist()
  notice('Settings saved locally')
}
on('settings','submit',settings)
fields.baseUrl.oninput=()=>{fields.apiKey.value=''}
fields.concurrency.oninput=estimate
fields.provider.onchange=()=>{
  fields.baseUrl.value=['http://localhost:8080/v1','https://api.openai.com/v1','https://openrouter.ai/api/v1'][fields.provider.selectedIndex]
  fields.apiKey.value=''
}
on('theme','change',async()=>{
  document.documentElement.dataset.theme=config.theme=$('theme').value
  await persist()
})
function telemetry(state) {
  if(!state) return show('telemetry','Telemetry disconnected')
  const p=state.telemetry?.pressure
  if(!p) return show('telemetry',state.message??JSON.stringify(state,null,2))
  show('telemetry',[
    'RAM available   '+p.mem_available_mib+' / '+p.mem_total_mib+' MiB',
    'PSI 10s   CPU '+p.cpu_psi_some_avg10+'%   RAM '+p.mem_psi_some_avg10+'%   I/O '+p.io_psi_some_avg10+'%',
    'Host workspaces   '+state.workspaces,
    'Heavy jobs   '+state.telemetry.heavy_active+' / '+state.telemetry.heavy_limit,
    'Systemd scope   '+(state.isolation?.systemd_scope?'available':'unavailable')
  ].join('\n'))
}
async function switchMode(native) {
  host?.close();host=null
  $('mode').value='local'
  show('telemetry','Disconnected')
  estimate()
  if(native) {
    $('native').open=true
    const bridge=fields.bridge.value
    $('connect').disabled=$('mode').disabled=true
    try { host=await connect(bridge,telemetry) }
    finally { $('connect').disabled=$('mode').disabled=false }
    $('mode').value='native'
    config.bridge=bridge
    await persist()
    notice('Native superd · live swarms, status and ws use the host. Files and benchmark stay local.')
  } else notice('Browser WASM · local repository')
  estimate()
}
on('mode','change',()=>switchMode($('mode').value==='native'))
click('connect',()=>switchMode(true))
click('export',async()=>{await writes;await exportSnapshot()})
click('import',()=>$('image').click())
on('image','change',async()=>{
  const file=$('image').files[0]
  $('image').value=''
  if(file && confirm('Replace browser files and settings with this snapshot?')) {
    await writes;await importSnapshot(file);location.reload()
  }
})
click('reset',async()=>{
  if(confirm('Erase browser files and settings and restore the starter repository?')) {
    await writes.catch(()=>{});await clearOsState();location.reload()
  }
})
async function cache() {
  await navigator.serviceWorker.register('./sw.js')
  await Promise.race([navigator.serviceWorker.ready, new Promise((_,reject)=>setTimeout(reject,15000))])
  const store=await caches.open('super-linux-os-v1')
  if((await store.keys()).length>=10 && await store.match('./super_os.wasm')) {
    show('cache','Cache ready');$('cache').className='ok'
  } else show('cache','Cache incomplete')
}
async function start() {
  lock(true)
  const [kernel,state]=await window.startup
  delete window.startup
  rpc=kernel.rpc
  show('size',kernel.size.toLocaleString()+' B')
  show('boot',ms(kernel.ms))
  config={...defaults,...state.config}
  for(const key of Object.keys(defaults)) if(fields[key]) fields[key].value=config[key]
  document.documentElement.dataset.theme=$('theme').value=config.theme
  storage(state)
  const initial=rpc({op:'fs_load',files:state.files??demo})
  const files=rpc({op:'fs_list'})
  lock(false)
  openFile(files.includes('src/auth.rs')?'src/auth.rs':files[0])
  grid();show('phase','Ready')
  log('super-wasm '+initial.version+'  ·  '+initial.base_files+' files  ·  '+initial.trigram_count+' trigrams')
  log('Type help for commands.')
  notice('Browser WASM · local repository')
  document.body.hidden=false
  performance.mark('super-linux-ready')
  if(!state.files) await persist()
}
start().catch(e=>{document.body.hidden=false;fail(e);show('phase','Boot error');$('reset').disabled=false;$('import').disabled=false;$('image').disabled=false})
window.addEventListener("load",()=>cache().catch(()=>show("cache","Cache unavailable")))
