// Run with node --test tests/offline.test.cjs. Synthetic accounts and an in-memory Tauri backend.
const fs = require('node:fs'), vm = require('node:vm'), assert = require('node:assert/strict')
const test = require('node:test')
const dir = require('node:path').join(__dirname, '../ui')
const from = p => fs.readFileSync(p, 'utf8')
function node() {
  const handlers = {}, classes = new Set()
  return { handlers, style:{}, dataset:{}, children:[], textContent:'', innerHTML:'',
    addEventListener(name, fn) {handlers[name]=fn},
    setAttribute(){}, append(...els){this.children.push(...els)}, appendChild(el){this.children.push(el)},
    querySelector(){return null}, querySelectorAll(){return []}, scrollTo(){}, insertAdjacentHTML(){},
    classList:{add:k=>classes.add(k), remove:k=>classes.delete(k), contains:k=>classes.has(k),
      toggle(k, on){if(on)classes.add(k);else classes.delete(k)}} }
}
const sub = id => ({id, status:'active', tariff_name:'Plan '+id, subscription_url:'https://test.invalid/'+id})
const profile = name => ({name})
let seq = 0
function app(disk = new Map(), boot = false) {
  const cache = disk.cache ??= new Map()
  const nodes = {}, el = k => nodes[k] ??= node()
  const s = {lookups:0, cache, list:[sub(1)], profiles:[profile('First'),profile('Second')], requests:[], disk, el}
  const invoke = async (op,args) => {
    if (boot && op==='autostart_enabled') return new Promise(()=>{})
    if (op==='load_subscription' || op==='restore_subscription') {
      const key = JSON.stringify([args.owner,args.url])
      let item = cache.get(key)
      if (op==='load_subscription') {
        s.requests.push(args.url)
        if(s.waitForServers) await s.waitForServers
        if(!s.offline) {
          item = {servers:[...s.profiles],saved_at:Date.now()}
          cache.set(key,item)
        } else if(!item) throw Error('mock offline')
      } else if (!item) return null
      s.engine = item.servers
      s.revision=(s.revision||0)+1
      return {...item, cached:op==='restore_subscription'||!!s.offline, revision:s.revision}
    }
    if(op==='connect') {assert.equal(args.revision,s.revision);s.connected=s.engine[args.index]?.name;return}
    if(op==='clear_subscription'){cache.clear();s.engine=[];s.cleared=true;return}
    if(op==='http' && s.http) return s.http(args.request)
    if(op==='probe') return s.probe ?? true
    if(op==='disconnect') { s.connected=null;return }
    if(op==='http') return {status:200,body:s.badJSON?'<html>Maintenance</html>':'{}'}
    return {}
  }
  const layout={matches:false,addEventListener(_,fn){this.changed=fn}}
  const win={
    isMaximized:async()=>false,
    setSize:async({width,height})=>{
      s.size=[width,height]
      layout.matches=width<650
      layout.changed()
    }
  }
  class LogicalSize {constructor(width,height){this.width=width;this.height=height}}
  const doc = {querySelector:el,querySelectorAll:()=>[],body:node(),createElement:node,addEventListener(){}}
  const c=vm.createContext({
    localStorage:{getItem:k=>disk.get(k)??null,setItem:(k,v)=>disk.set(k,String(v)),removeItem:k=>disk.delete(k)},
    document:Object.assign(doc,{documentElement:node()}),window:{matchMedia:()=>layout, screen:{availWidth:1600,availHeight:900},
      __TAURI__:{core:{invoke},dpi:{LogicalSize},event:{listen(){}},window:{getCurrentWindow:()=>win}}},
    crypto:{randomUUID:()=> 'synthetic'+(++seq)}, location:{reload(){}},console,
    setInterval(){},clearInterval(){},setTimeout(fn,ms){if(ms===700)fn()},clearTimeout(){},
  })
  // The boot case runs the real entry point, other tests call enter explicitly.
  s.theme=()=>doc.documentElement.dataset.theme
  vm.runInContext(from(dir+'/appearance.js'),c,{filename:dir+'/appearance.js'})
  vm.runInContext(from(dir+'/api.js'),c,{filename:dir+'/api.js'})
  const script=from(dir+'/app.js')
  vm.runInContext(boot?script:script.replace(/^\(async \(\) => \{[\s\S]*?^\}\)\(\);/m,''),c,{filename:dir+'/app.js'})
  Object.assign(s,vm.runInContext('({state,store,api,enter,applyTheme,initLayout,serverIndices,loadSubscription,switchSubscription,refreshAll,connect,buy,serviceHealth,refreshTokens})',c))
  vm.runInContext('loadBalance=loadAccount=loadTariffs=async()=>{};trafficWatch=()=>{};',c)
  s.api.subscriptions = async()=> {s.lookups++;if(s.offline) throw Error('mock offline');return {subscriptions:s.list}}
  s.api.subscription = s.api.connectionLink = async()=>null
  s.login = id=>s.store.save({access_token:'sample'+id,refresh_token:'session'+id})
  return s
}

async function setup() {
  const a=app()
  a.login('A')
  await a.enter()
  assert.equal(a.requests.length,1)
  return a
}

test('restart immediately restores the selected server, manual refresh bypasses cache',async()=>{
  const a=app()
  a.login('A')
  a.disk.set('dp_server','1')
  await a.enter()
  const b=app(a.disk)
  b.disk.set('dp_autoconnect','1')
  await b.enter()
  assert.equal(b.connected,'Second')
  assert.equal(b.lookups,0)
  assert.equal(b.requests.length,0)
  assert.equal(b.state.loadingServers,false)
  assert.equal(b.serviceHealth.down,false)
  b.profiles.reverse()
  await b.refreshAll(node())
  assert.equal(b.lookups,1)
  assert.equal(b.requests.length,1)
  assert.equal(b.state.servers[b.state.selected].name,'Second')
})

test('old copy remains usable during a stalled refresh and after timeout',async()=>{
  const a=await setup()
  for (const item of a.cache.values()) item.saved_at=Date.now()-31*60000
  const b=app(a.disk)
  let resume
  b.waitForServers=new Promise(resolve=>{resume=resolve})
  b.offline=true
  await b.enter()
  assert.equal(b.lookups,1)
  assert.equal(b.requests.length,1)
  assert.equal(b.state.loadingServers,false)
  await b.connect()
  assert.equal(b.connected,'First')
  resume()
  await new Promise(setImmediate)
  assert.equal(b.state.servers.length,2)
  assert.equal(b.state.activeServer.name,'First')
})

test('multiple subscriptions survive restart and offline switching',async()=>{
  const a=app()
  a.login('A')
  a.list=[sub(1),sub(2)]
  await a.enter()
  a.profiles=[profile('Other')]
  await a.switchSubscription(1)
  const b=app(a.disk)
  b.offline=true
  await b.enter()
  assert.equal(b.state.subscription.id,2)
  assert.equal(b.state.servers[0].name,'Other')
  await b.switchSubscription(0)
  assert.equal(b.state.subscription.id,1)
  assert.equal(b.state.servers[0].name,'First')
  assert.equal(b.requests.length+b.lookups,0)
})

test('guest restart uses only the saved guest URL',async()=>{
  const a=app()
  a.store.guestSubscription=sub(5).subscription_url
  await a.enter()
  const b=app(a.disk)
  b.offline=true
  await b.enter()
  assert.equal(b.requests.length+b.lookups,0)
  await b.connect()
  assert.equal(b.connected,'First')
  b.store.guestSubscription=sub(6).subscription_url
  const c=app(b.disk)
  c.offline=true
  await c.enter()
  assert.equal(c.state.servers.length,0)
})

test('cache miss, damaged metadata and another session never restore a foreign server',async()=>{
  for (const change of [b=>b.login('B'),b=>b.disk.set('dp_base','https://other.invalid'),
    b=>b.disk.set('dp_last_subs','{'), b=>b.cache.clear()]) {
    const a=await setup()
    const b=app(a.disk)
    change(b)
    b.offline=true
    await b.enter()
    assert.equal(b.state.servers.length,0)
    assert.equal(b.lookups,1)
  }
})

test('late refresh cannot resurrect a signed-out session',async()=>{
  const a=await setup()
  const saved=JSON.parse(a.disk.get('dp_last_subs'))
  delete saved.savedAt
  a.disk.set('dp_last_subs', JSON.stringify(saved))
  const b=app(a.disk)
  let resume
  b.api.subscriptions=()=>new Promise(resolve=>{resume=resolve})
  await b.enter()
  assert.equal(b.state.servers.length,2)
  await b.store.clear()
  resume({subscriptions:[sub(1)]})
  await new Promise(setImmediate)
  assert.equal(b.cache.size,0)
  assert.equal(b.requests.length,0)
  assert.equal(b.state.servers.length,0)
  assert(!b.disk.has('dp_last_subs'))
})

test('startup restores before OS autostart settings resolve',async()=>{
  const a=await setup()
  const b=app(a.disk,true)
  await new Promise(setImmediate)
  assert.equal(b.state.servers[0].name,'First')
  assert.equal(b.requests.length+b.lookups,0)
})

test('stale days_left is recalculated, expired profiles do not auto-connect',async()=>{
  const a=app()
  a.login('A')
  a.list=[{...sub(1),days_left:90,end_date:new Date(Date.now()+36*3600000).toISOString()}]
  await a.enter()
  const b=app(a.disk)
  await b.enter()
  assert.match(b.el('#days').textContent,/^2 /)
  const saved=JSON.parse(a.disk.get('dp_last_subs'))
  saved.list[0].end_date='2020-01-01T00:00:00Z'
  a.disk.set('dp_last_subs', JSON.stringify(saved))
  a.disk.set('dp_autoconnect','1')
  const c=app(a.disk)
  c.offline=true
  await c.enter()
  await new Promise(setImmediate)
  assert.equal(c.lookups,1)
  assert(!c.connected)
})

test('missing plan metadata on refresh keeps the known list and connection',async()=>{
  const a=await setup()
  a.api.subscriptions=async()=>({})
  a.offline=true
  await a.refreshAll(node())
  assert.equal(a.state.subscription.id,1)
  await a.connect()
  assert.equal(a.connected,'First')
})

test('search and latency sorting keep the original engine index',async()=>{
  const a=app()
  a.login('A')
  a.profiles=['🇳🇱 Нидерланды • Амстердам','🇩🇪 Германия • Франкфурт','🇵🇱 LTE • Польша • Варшава'].map(profile)
  await a.enter()
  a.state.pings=[-1,70,23]
  a.el('#sortServers').handlers.click()
  assert.deepEqual([...a.serverIndices()],[2,1,0])
  a.el('#serverSearch').value='ВарШ lte'
  a.el('#serverSearch').handlers.input()
  assert.deepEqual([...a.serverIndices()],[2])
  const row=a.el('#serverList').children.at(-1)
  await row.handlers.click()
  await a.connect()
  assert.equal(a.connected,a.profiles[2].name)
  assert.equal(a.el('#latencyValue').textContent,'23 мс')
  a.el('#serverSearch').value='none'
  a.el('#serverSearch').handlers.input()
  assert.equal(a.serverIndices().length,0)
  assert.equal(a.state.activeServer.name,a.connected)
})

test('layout and all themes persist independently without resetting the tunnel or reloading',async()=>{
  const a=await setup()
  await a.connect()
  const original=a.state.activeServer
  const since=a.state.connectedSince
  a.initLayout()
  await a.el('#layoutToggle').handlers.click()
  assert.deepEqual(a.size,[392,648])
  assert.equal(a.disk.get('dp_layout'),'compact')
  assert.equal(a.theme(),'alpine')
  for(const name of ['alpine','graphite','indigo','night','sunset']){
    a.applyTheme(name)
    assert.equal(a.theme(),name)
    assert.equal(a.disk.get('dp_theme'),name)
    assert.equal(a.disk.get('dp_layout'),'compact')
  }
  assert.equal(a.state.activeServer,original)
  assert.equal(a.state.connectedSince,since)
  assert.equal(a.requests.length,1)
  const b=app(a.disk)
  b.initLayout()
  await new Promise(setImmediate)
  assert.deepEqual(b.size,[392,648])
  assert.equal(b.theme(),'sunset')
  await b.el('#layoutToggle').handlers.click()
  assert.deepEqual(b.size,[768,620])
  assert.equal(b.disk.get('dp_layout'),'wide')
  assert.equal(b.theme(),'sunset')
})
