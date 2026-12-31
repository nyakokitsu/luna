// Usage: node tests/web_overview.cjs web/index.html
const fs=require('node:fs'),vm=require('node:vm'),assert=require('node:assert/strict');
const source=fs.readFileSync(process.argv[2],'utf8');
const metrics={},img={removeAttribute(name){delete this[name]}};
const fallback={setAttribute(name){this[name]=true},removeAttribute(name){delete this[name]}};
let overview=true,requests=0;
const elements={'#dev-metrics':metrics,'#dev-img':img,'#dev-fb':fallback,
  '#v-overview':{classList:{contains:()=>overview}}};
const context={
  $:s=>elements[s],esc:String,telemetryState:{endpoint:'https://example.test/events'},
  dev:{features:['battery.sysfs']},document:{hidden:false},loadSensors:()=>requests++,
};
vm.createContext(context);
const part=(first,next)=>{
  const i=source.indexOf(first),j=source.indexOf(next,i);
  assert(i>=0&&j>i);
  vm.runInContext(source.slice(i,j),context);
};
part('const MODEL_NAMES =','async function sendDevice()');
part('function refreshBattery()', 'setInterval(refreshBattery,');
function display(list){
  context.list=list;
  vm.runInContext('volume=45;sensors=list;renderMetrics()',context);
  return metrics.innerHTML;
}
const sensor=value=>({kind:'battery',unit:'percent',value});
const temp={kind:'temperature',value:44.2,unit:'celsius'};
assert.match(display([sensor(83),temp]),/Громкость.*45%.*Температура.*44 °C.*Заряд.*83%/);
for(const n of [0,100])assert.ok(display([sensor(n)]).includes(`<b>${n}%</b>`));
for(const value of [undefined,null,NaN,Infinity,-1,101,'50'])assert.doesNotMatch(display([sensor(value)]),/Заряд/);
assert.doesNotMatch(display([temp,{kind:'battery',unit:'volts',value:4}]),/Заряд/);
assert.doesNotMatch(display([temp]),/Заряд/);
context.setDevicePhoto('mango');
assert.match(img.src,/^data:image\/svg\+xml/);
img.onload();
assert.ok(!img.hidden&&fallback.hidden);
context.setDevicePhoto('yandexmini_2');
assert.equal(img.src,'https://example.test/models/yandexmini_2.webp');
img.onerror();
assert.ok(img.hidden&&!fallback.hidden);
context.refreshBattery();
assert.equal(requests,1);
overview=false;context.refreshBattery();
overview=true;context.document.hidden=true;context.refreshBattery();
context.document.hidden=false;context.dev={features:[]};context.refreshBattery();
assert.equal(requests,1);
console.log('OVERVIEW_PASS: sensor range, missing readings, layout order, Street image, default photos, visible updates');
