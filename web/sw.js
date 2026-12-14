const NAME = 'super-linux-os-v1'
const assets = ['index.html','styles.css','app.js','kernel.js','opfs.js','demo_repo.js',
  'manifest.json','icon-192.png','icon-512.png','super_os.wasm']
const urls = assets.map(path => new URL(path, self.registration.scope).href)

self.addEventListener('install', event => event.waitUntil((async () => {
  const cache = await caches.open(NAME)
  await cache.addAll(urls.map(url => new Request(url, {cache:'reload'})))
  await self.skipWaiting()
})()))
self.addEventListener('activate', event => event.waitUntil((async () => {
  for (const name of await caches.keys()) {
    if (name.startsWith('super-linux-os-') && name !== NAME) await caches.delete(name)
  }
  await self.clients.claim()
})()))
let opened
self.addEventListener('fetch', event => {
  const url = new URL(event.request.url)
  if (event.request.method !== 'GET' || url.pathname.startsWith('/api/')) return
  const key = url.href === self.registration.scope ? urls[0] : url.href
  if (!urls.includes(key)) return
  event.respondWith((async () => {
    const cache = await (opened ??= caches.open(NAME))
    const hit = await cache.match(key)
    if (hit) return hit
    const response = await fetch(event.request)
    if (response.ok) await cache.put(key, response.clone())
    return response
  })())
})
