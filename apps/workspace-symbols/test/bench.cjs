// Run against the same seeded workspace as the retrieval benchmark.
const fs = require('node:fs'), path = require('node:path');
const {makeVscode, location, fileUri} = require('./fakes.cjs');
const {createHandler} = require('../navigation.cjs');
(async () => {
 const root=fs.realpathSync(path.join(process.argv[2],'source'));
 const file=path.join(root,'pkg0/item0.rs'), docs={[file]:{lines:['refresh_cache_0']}};
 const results=Array.from({length:200},(_,i)=>location(path.join(root,'pkg'+(i%32),'item'+i+'.'+['rs','ts','md'][i%3]),0));
 const vscode=makeVscode({docs,commandResults:{'vscode.executeReferenceProvider':()=>results}});
 // Editor-resident result documents have stable identity and versions across calls.
 vscode.workspace.textDocuments=results.map(r=>{const text=fs.readFileSync(r.uri.fsPath,'utf8').split(/\r?\n/);return {uri:r.uri,version:1,lineCount:text.length,lineAt:i=>({text:text[i]})}});
 const handler=createHandler(vscode,{rootUri:fileUri(root)});
 const start=performance.now();
 for(let i=0;i<100;i++){const r=await handler({jsonrpc:'2.0',id:i,method:'tools/call',params:{name:'find_references',arguments:{file_path:file,line:1,symbol:'refresh_cache_0'}}});if(!r.result.content[0].text.startsWith('200 results:'))throw Error(r.result.content[0].text);}
 console.log('locations_per_s='+Math.round(20000/((performance.now()-start)/1000)));
})().catch(e=>{console.error(e);process.exitCode=1});
