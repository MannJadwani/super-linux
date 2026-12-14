import {lane,limit} from './demo_repo.js'

const encoder = new TextEncoder(), decoder = new TextDecoder()
const now = () => performance.now()
function unwrap(result) {
  if (result.status === 'error') throw Error(result.message)
  return result.status === 'ok' ? result.data : result
}

export async function boot() {
  const start = now()
  const response = await fetch("./super_os.wasm")
  if (!response.ok) throw Error('Kernel unavailable · HTTP '+response.status)
  const length = !response.headers.has('Content-Encoding') && Number(response.headers.get('Content-Length'))
  const bytes = length ? null : response.clone().arrayBuffer()
  let instance
  try { ({instance} = await WebAssembly.instantiateStreaming(response)) }
  catch {
    const fallback = bytes ?? (response.bodyUsed ? (await fetch('./super_os.wasm')) : response).arrayBuffer()
    ;({instance} = await WebAssembly.instantiate(await fallback))
  }
  const ms = now()-start
  const {memory,super_alloc,super_free,super_dispatch} = instance.exports
  if (!super_dispatch) throw Error('Kernel missing super_dispatch')
  function rpc(op) {
    const input = encoder.encode(JSON.stringify(op))
    const ptr = super_alloc(input.length)
    let packed
    try {
      new Uint8Array(memory.buffer,ptr,input.length).set(input)
      packed = BigInt.asUintN(64,super_dispatch(ptr,input.length))
    } finally { super_free(ptr,input.length) }
    const outPtr = Number(packed >> 32n), outLen = Number(packed & 0xffffffffn)
    let output
    try { output = decoder.decode(new Uint8Array(memory.buffer,outPtr,outLen)) }
    finally { super_free(outPtr,outLen) }
    return unwrap(JSON.parse(output))
  }
  return {rpc, ms, size:length || (await bytes).byteLength}
}

async function post(url, body, key, signal) {
  const headers = {'Content-Type':'application/json'}
  if (key) headers.Authorization = 'Bearer '+key
  const response = await fetch(url,{method:'POST',headers,body:JSON.stringify(body),signal})
  if (!response.ok) throw Error('HTTP '+response.status+' · '+new URL(url).host)
  return response.json()
}

export async function connect(base, telemetry) {
  const origin = new URL(base || location.origin).origin
  const rpc = async op => unwrap(await post(origin+'/api/'+(op.op==='batch'?'batch':'rpc'),
    op.op==='batch'?{ops:op.ops}:op, null, op.op==='status'?AbortSignal.timeout(5000):undefined))
  const status = await rpc({op:'status'})
  const socket = new WebSocket(origin.replace(/^http/,'ws')+'/api/ws')
  socket.onmessage = ({data}) => {
    const frame = JSON.parse(data)
    if (frame.event==='telemetry') telemetry(frame.payload.data ?? frame.payload)
  }
  socket.onclose = ()=>telemetry(null)
  telemetry(status)
  return {rpc, origin, close(){socket.onclose=null; socket.close()}}
}

export function nativeSwarm(host,count,cfg,task) {
  return host.rpc({op:'swarm_run',repo:cfg.repo, provider:'openai_compat',
    base_url:cfg.baseUrl,api_key:cfg.apiKey,model:cfg.model,max_llm_concurrency:cfg.concurrency,
    max_turns:4,auto_commit:true,flush_to_disk:false,
    tasks:Array.from({length:count},(_,i)=>({id:'agent-'+i,task:task+' (agent '+(i+1)+' of '+count+')'}))})
}

async function generate(job, cfg, signal) {
  const response = await post(cfg.baseUrl.replace(/\/+$/,'')+'/chat/completions',{
    model:cfg.model,max_tokens:512,messages:[
      {role:'system',content:'Return only the replacement Rust function. Keep its name and signature. No Markdown.'},
      {role:'user',content:cfg.task+'\n'+job.source}
    ]},cfg.apiKey,signal)
  const text = response.choices?.[0]?.message?.content?.trim().replace(/^```(?:rust)?\s*|\s*```$/g,'')
  if (!text?.startsWith('pub fn '+job.symbol+'(') || !text.endsWith('}')) throw Error('Invalid replacement for '+job.symbol)
  return text
}

// Stage every overlay before committing so shared files have a common ancestor.
export async function swarm(rpc, count, update, persist, cfg=null) {
  const start = now(), run = crypto.randomUUID()
  const jobs = Array.from({length:count},(_,i)=>({...lane(i),id:run+'-'+i,state:'queued'}))
  const stats = {spawned:0,merged:0,conflicts:0,committed:0,failed:0}
  const active = new Set()
  let last = start
  async function paint(force=false) {
    if (!force && now()-last<16) return
    update(jobs,stats)
    await new Promise(resolve=>setTimeout(resolve,0))
    last=now()
  }
  function batch(items, op, done) {
    const replies = rpc({op:'batch',ops:items.map(op)})
    let error
    replies.forEach((reply,i)=>{
      try { done(items[i],unwrap(reply)) } catch(e) { error ??= e }
    })
    if (error) throw error
  }
  try {
    batch(jobs,j=>({op:'ws_spawn',id:j.id}),j=>{
      active.add(j.id); j.state='spawned'; stats.spawned++
    })
    stats.spawn=now()-start
    await paint(true)
    const work = now()
    for (let i=0;i<count;i+=20) {
      const group = jobs.slice(i,i+20)
      for (const j of group) j.state='searching'
      await paint()
      batch(group,j=>({op:'search',workspace:j.id,pattern:j.symbol,literal:true,max_results:1}), (j,data)=>{
        if (!(data.matches ?? data.results ?? data).length) throw Error('Missing '+j.symbol+' in the starter repository')
        j.state='editing'
      })
      batch(group,j=>({op:'read_symbol',workspace:j.id,path:j.path,symbol:j.symbol}), (j,data)=>{
        j.source=data.content ?? data.body ?? data
        if (!cfg) j.replacement=limit(j.symbol,j.source.includes('min(64)')?32:64)
      })
      await paint()
    }
    if (cfg) {
      let next=0
      const controller = new AbortController()
      const signal = AbortSignal.any([controller.signal,AbortSignal.timeout(600000)])
      async function worker() {
        while(next<count && !signal.aborted) {
          const job = jobs[next++]
          try { job.replacement=await generate(job,cfg,signal) }
          catch(e) { controller.abort(e); throw e }
          job.state='ready'
          await paint()
        }
        signal.throwIfAborted()
      }
      await Promise.all(Array.from({length:Math.min(count,cfg.concurrency)},worker))
    }
    for (let i=0;i<count;i+=20) {
      batch(jobs.slice(i,i+20),j=>({op:'replace_symbol',workspace:j.id,path:j.path,
        symbol:j.symbol,replacement:j.replacement}),j=>j.state='ready')
      await paint()
    }
    stats.work=now()-work
    await paint(true)
    const commit=now()
    for (let i=0;i<count;i+=10) {
      batch(jobs.slice(i,i+10),j=>({op:'ws_commit',id:j.id}),(j,result)=>{
        if (result.committed===false || result.conflicts?.length) {
          stats.conflicts++; j.state='conflict'
        } else {
          const auto=result.auto_merged ?? result.auto_merged_files ?? 0
          stats.merged+=Array.isArray(auto)?auto.length:Number(auto)
          stats.committed++; j.state='committed'
        }
      })
      await paint()
    }
    stats.commit=now()-commit
  } finally {
    for (const id of active) {
      try { rpc({op:'ws_destroy',id}) } catch { /* Some kernels close on commit. */ }
    }
    if (stats.committed) await persist()
    stats.total=now()-start
    update(jobs,stats)
  }
  return stats
}
