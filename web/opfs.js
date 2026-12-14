const names = ['snapshot.json', 'config.json']
let backend
async function opfs() {
  const root = await navigator.storage.getDirectory()
  const dir = await root.getDirectoryHandle('super-os', {create:true})
  return {
    name:'OPFS',
    async read(key) {
      try { return await (await (await dir.getFileHandle(key)).getFile()).text() }
      catch (e) { if (e.name !== 'NotFoundError') throw e }
    },
    async write(key, value) {
      const handle = await dir.getFileHandle(key, {create:true})
      const stream = await handle.createWritable()
      await stream.write(value)
      await stream.close()
    },
    async remove(key) {
      try { await dir.removeEntry(key) }
      catch (e) { if (e.name !== 'NotFoundError') throw e }
    }
  }
}
async function idb() {
  const db = await new Promise((resolve, reject) => {
    const request = indexedDB.open('super-os', 1)
    request.onupgradeneeded = () => request.result.createObjectStore('state')
    request.onsuccess = () => resolve(request.result)
    request.onerror = () => reject(request.error)
  })
  function run(method, ...args) {
    return new Promise((resolve, reject) => {
      const tx = db.transaction('state', method === 'get' ? 'readonly' : 'readwrite')
      const request = tx.objectStore('state')[method](...args)
      tx.oncomplete = () => resolve(request.result)
      tx.onabort = () => reject(tx.error)
    })
  }
  return {name:'IndexedDB', read:key=>run('get',key),
    write:(key,value)=>run('put',value,key), remove:key=>run('delete',key)}
}
async function select() {
  try { return await opfs() } catch {}
  try { return await idb() } catch {}
  return {name:'localStorage', read:key=>localStorage.getItem('super-os/'+key),
    write:(key,value)=>localStorage.setItem('super-os/'+key,value),
    remove:key=>localStorage.removeItem('super-os/'+key)}
}
const storage = () => backend ??= select()
function info(db, values) {
  return {backend:db.name, bytes:new Blob(values.map(v=>v ?? '')).size}
}
export async function saveOsState(filesMap, config) {
  const db = await storage()
  const values = [JSON.stringify(filesMap), JSON.stringify(config)]
  await Promise.all(names.map((key,i)=>db.write(key,values[i])))
  return info(db,values)
}
export async function loadOsState() {
  const db = await storage()
  const values = await Promise.all(names.map(key=>db.read(key)))
  return {...info(db,values), files:JSON.parse(values[0] || 'null'), config:JSON.parse(values[1] || '{}')}
}
export async function clearOsState() {
  const db = await storage()
  await Promise.all(names.map(key=>db.remove(key)))
}
export async function exportSnapshot() {
  const {files,config} = await loadOsState()
  const {apiKey, ...safe} = config
  const link = document.createElement('a')
  link.download = 'super-linux.json'
  link.href = URL.createObjectURL(new Blob([JSON.stringify({files,config:safe})], {type:'application/json'}))
  link.click()
  setTimeout(()=>URL.revokeObjectURL(link.href), 10000)
}
export async function importSnapshot(file) {
  const {files,config={}} = JSON.parse(await file.text())
  if (!files || typeof files !== 'object' || Array.isArray(files) ||
      Object.entries(files).some(([path,text])=>!path || typeof text !== 'string') ||
      !config || typeof config !== 'object' || Array.isArray(config)) throw Error('Invalid OS image')
  delete config.apiKey
  return saveOsState(files,config)
}
