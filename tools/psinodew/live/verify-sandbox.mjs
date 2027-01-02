// Live-capture regression. Run through verify-merged.mjs --sandbox.
// The private keys are generated locally and never leave this process.
import assert from "node:assert/strict";
import {createHash} from "node:crypto";
import {readFileSync} from "node:fs";
import {join} from "node:path";
import {brotliDecompressSync} from "node:zlib";
import {newActor,signAction,signActions} from "../home/test-wallet.mjs";

const hex=s=>Buffer.from(s,"hex");
function call(w,metadata,body="") {
    const meta=Buffer.from(JSON.stringify(metadata));
    const size=Buffer.alloc(4);
    size.writeUInt32LE(meta.length);
    const response=w(43,Buffer.concat([size,meta,Buffer.from(body)]));
    const split=4+response.readUInt32LE();
    const info=JSON.parse(response.subarray(4,split));
    return {info,bytes:response.subarray(split)};
}
function request(w,account,target,body="",user,status=200) {
    const method=target==="/graphql"?"POST":"GET";
    const {info,bytes}=call(w,{account,method,target,user,contentType:"application/graphql"},body);
    assert.equal(info.status,status);
    if(method==="GET") return bytes;
    assert.equal(info.compiled,true);
    assert.equal(info.contentType,"application/json");
    return JSON.parse(bytes);
}
function balance(w,token,who,as) {
    const query='{address(tokenId:'+token+',trustee:"'+who+'",beneficiary:"'+who+'",kind:0,tag:0){amount}}';
    return request(w,"tokens","/graphql",query,as);
}
function balances(w,token) {
    return ["alicebob","carolbob"].map(name=>balance(w,token,name,name).data.address.amount);
}
// Optional reproduction of Home's exact App Store card selection.
// Read the verified content cache only. No provider is contacted here.
function hydrate(w,root) {
    const cards=()=>request(w,"appstore","/graphql",
        '{apps(first:100,category:"",search:""){edges{node{account name line icon}} hasNextPage}}',
        "alicebob");
    const seen=new Set();
    let bytes=0;
    const run=fn=>{
        for (;;) {
            try {return fn();}
            catch(e) {
                const cid=e.message.match(/^Missing verified chunk (bafkrei[a-z2-7]{52})$/)?.[1];
                if(!cid || seen.has(cid)) throw e;
                seen.add(cid);
                const leaf=readFileSync(join(root,cid));
                const mounted=w(49,leaf);
                assert.deepEqual(mounted,{cid,bytes:leaf.length});
                bytes+=leaf.length;
            }
        }
    };
    const answer=run(cards);
    assert.equal(answer.errors,undefined);
    assert.ok(answer.data.apps.edges.length>0);
    assert.deepEqual(cards(),answer);
    assert(answer.data.apps.edges.some(e=>e.node.account==="profiles" && e.node.name==="Profile"));
    const catalog={leaves:seen.size,bytes,cards:answer.data.apps.edges.length};
    // Compare the store's output to independent Files resolution and
    // a separate Brotli implementation. Never instantiate the signer.
    const {sites}=w(44,Buffer.from(JSON.stringify(["tokens","verify-384","profiles"])));
    const listings={};
    for(const [app,kind,path,type,limit] of [
        ["profiles","icon","/appstore/img/icon.svg","image/svg+xml",3072],
        ["tokens","icon","/listing/appstore/img/icon.svg","image/svg+xml",3072],
        ["tokens","banner","/listing/appstore/img/banner.svg","image/svg+xml",6144],
        ["verify-384","signer","/signer.wasm","application/wasm",1<<20],
    ]){
        const file=sites[app].files.find(f=>f.path===path);
        assert.equal(file.chunks.length,1);
        assert.match(file.cid,/^bafkrei[a-z2-7]{52}$/);
        const raw=readFileSync(join(root,file.cid));
        const chunk=run(()=>call(w,{account:"ipfs",method:"POST",target:"/graphql",
            contentType:"application/x-ipfs-chunk"},file.cid));
        assert.equal(chunk.info.status,200);
        assert.equal(chunk.info.compiled,false);
        assert.equal(chunk.info.contentType,"application/octet-stream");
        assert.ok(chunk.bytes.equals(raw));
        const expected=file.encoding==="br"?brotliDecompressSync(raw,{maxOutputLength:limit}):raw;
        const ask={account:"appstore",method:"GET",target:"/listing/"+app+"/"+kind};
        const res=run(()=>call(w,ask));
        assert.equal(res.info.status,200,ask.target);
        assert.equal(res.info.contentType,type);
        assert.ok(res.bytes.equals(expected),ask.target);
        const headers=res.info.headers;
        assert.equal(headers.ETag,'"'+file.cid+'"');
        assert.equal(headers["Cache-Control"],"no-cache");
        assert.equal(headers["X-Content-Type-Options"],"nosniff");
        assert.match(headers["Content-Security-Policy"],/sandbox; default-src 'none'/);
        const unchanged=call(w,{...ask,ifNoneMatch:"W/"+headers.ETag});
        assert.equal(unchanged.info.status,304);
        assert.equal(unchanged.bytes.length,0);
        // A proxy has no access to the app's active content. The only SVG
        // exception comes from a real browser image request.
        const proxied={...ask,via:"home"};
        assert.equal(call(w,proxied).info.status,403);
        const image=call(w,{...proxied,picture:true});
        if(type==="image/svg+xml"){
            assert.equal(image.info.status,200);
            assert.equal(image.info.headers.Vary,"Sec-Fetch-Dest");
            assert.equal(image.info.headers["Content-Security-Policy"],"sandbox; default-src 'none'");
            assert.equal(image.info.headers["X-Content-Type-Options"],"nosniff");
            assert.ok(image.bytes.equals(expected));
        } else assert.equal(image.info.status,403);
        listings[ask.target]={bytes:res.bytes.length,storedBytes:raw.length,cid:file.cid};
    }
    for(const path of ["tokens/shot/1","tokens/shot/6","tokens/signer","alicebob/icon",
                        "tokens/shot/7","tokens/shot/01","tokens/icon/extra","tokens/secret"])
        run(()=>request(w,"appstore","/listing/"+path,"",undefined,404));
    // Unknown targets and unsupported site encodings are handled by
    // each registered guest. Neither path invokes the App Store.
    run(()=>request(w,"tokens","/invalid","",undefined,406));
    run(()=>request(w,"tokens","/listing/tokens/icon","",undefined,406));
    run(()=>request(w,"branding","/network_logo","",undefined,404));
    return {...catalog,listings};
}

// Decoded SHA-256 digests independently obtained from the capture's
// Host.psi and HostLoginPrompt.psi package files. No plugin is instantiated.
// `head`: the fork's head. With a fork the catalog is read there, so a site
// the fork publishes is listed; at the seed it lists the checkpoint's sites.
function checkFiles(w,root,head) {
    const files=[
        ["/accounts.wasm","cbb7130cb3c7f6ef7f96704acaccb14b557e62514339ac769c32e2cd62e64b34"],
        ["/auth.wasm","491b2c7b915fb346564aced00ec44c7728326e69b2c9f203961888e55930b51c"],
        ["/client.wasm","076a7c7a2ccee506c8e9b077dee2ced1226a002b4c5b6ff036cc7a3cb8d9aaf1"],
        ["/crypto.wasm","c1cfa3b40e8c7e6fbefee696bc7ac11c615c27b9d4bb41a1090586748dce4af0"],
        ["/db.wasm","a8609cee350f4bf772a4ddfe27dc73e977243205309efb22e87eb8a185566811"],
        ["/http.wasm","5672e186f52d6f2caf41d5a96e580119d543f63f188696f998fd8f232767eff3"],
        ["/login.wasm","0c380645c42da0d3abfa215a55d144fc4bcb969d4baea64d44076d2a3a22e6df"],
        ["/prompt.wasm","cce8cb024d82569a28c9692f037614e10bc18495434a0a2e87718f705cdd7a93"],
        ["/types.wasm","0b888dd57e449851c657899fd3d537f8b664811e365b37924df30825f27e8e8c"],
        ["/vault.wasm","4b706a6f726ad185ce8922251fa9b0840db8544496c9772a28351cf0e0353b81"],
        ["/login-prompt.wasm","c94756089b066eedc41a18450df75c8947343beff42f248384ae5b3c30250314"],
    ];
    const catalog=w(44,Buffer.from(JSON.stringify(["profiles","host","tokens"])));
    assert.equal(catalog.id,head.blockId);
    assert.equal(catalog.height,head.height);
    assert.equal(catalog.sandbox,true);
    assert.deepEqual(catalog.missing,[]);
    const {profiles,host}=catalog.sites;
    const get=(site,path)=>{
        assert.match(site.cid,/^bafybei[a-z2-7]{52}$/);
        const file=site.files.find(f=>f.path===path);
        assert(file,path);
        const data=Buffer.concat(file.chunks.map(part=>{
            const contents=readFileSync(join(root,part.cid));
            assert.equal(contents.length,part.bytes);
            const checked=w(49,contents);
            assert.equal(checked.cid,part.cid);
            return contents;
        }));
        assert.equal(data.length,file.bytes);
        return file.encoding==="br"?brotliDecompressSync(data,{maxOutputLength:8<<20}):data;
    };
    let bytes=0;
    for(const [target,expected] of files){
        const data=get(host,target);
        assert.equal(createHash("sha256").update(data).digest("hex"),expected,target);
        bytes+=data.length;
    }
    // Static documents are served from Files, never synthesized by the query transport.
    request(w,"host","/absent.wasm","",undefined,404);
    const prefix=profiles.files.some(f=>f.path==="/psibase.json")?"/site":"";
    const doc=get(profiles,prefix+"/index.html");
    assert.match(doc.toString(),/id="display-name"/);
    assert.match(get(profiles,prefix+"/_csp").toString(),/frame-ancestors [^;]*home\.\{\{root\}\}/);
    for(const path of ["/approve.html","/welcome.html"])
        assert.match(get(profiles,prefix+path).toString(),/<html/i);
    assert.equal(get(profiles,"/client/client-plugin.wasm").readUInt32LE(),0x6d736100);
    assert.match(get(host,"/_csp").toString(),/frame-ancestors/);
    assert.equal(get(host,"/_spa").length,0);
    return {host:host.cid,modules:files.length,bytes,profiles:profiles.cid,profileBytes:doc.length};
}

// Independently generated by the pinned Rust App Store Wrapper::pack_from
// for actions taking one AccountNumber. These vectors belong to the test.
// Nothing in transaction admission or replay needs to know this service.
function store(action,app,sender) {
    const methods={add:30540034973106176n,remove:7372392590005501952n,refresh:7239536400998072320n};
    const accounts={tokens:2280627857514299392n,"verify-384":8180758304852639744n,
                    alicebob:655185391661350912n,carolbob:5402346343618314240n};
    const data=Buffer.alloc(9);
    data[0]=8;
    data.writeBigUInt64LE(accounts[app],1);
    return {sender:accounts[sender],service:882327239096532992n,method:methods[action],data};
}
function myApps(w,user="alicebob") {
    return request(w,"appstore","/graphql","{myApps} ",user).data.myApps;
}

export async function verifySandbox(w,reopen,native) {
    const a=await newActor(),b=await newActor();
    const keys=Buffer.from(JSON.stringify({alicebob:a.publicHex,carolbob:b.publicHex}));
    const rejected={};
    function fails(name,run,why) {
        assert.throws(run,e=>{
            rejected[name]=e.message;
            return !(e instanceof WebAssembly.RuntimeError)&&why.test(e.message);
        },name);
    }
    fails("push before fork",()=>w(45),/phase/);
    const schema=call(w,{account:"transact",method:"GET",target:"/pql-schema",via:"home"});
    assert.equal(schema.info.status,200);
    assert.equal(schema.info.headers["Content-Disposition"],"attachment");
    assert.equal(schema.info.contentType,"application/octet-stream");
    assert.ok(schema.bytes.length>0);
    const icon={method:"GET",account:"appstore",target:"/listing/tokens/icon"};
    fails("node local",()=>call(w,{...icon,account:"x-http"}),/account/);
    fails("common proxy",()=>call(w,{...icon,target:"/common/chainid",via:"home"}),/proxy/);
    fails("listing POST",()=>call(w,{...icon,method:"POST"}),/route/);
    fails("listing header",()=>call(w,{...icon,ifNoneMatch:"x\ny"}),/header/);
    for(const target of ["/listing/tokens/../icon","/listing/%74okens/icon","//example.test",
                         "/%2e%2e","/common/set-host-cookie","/_node/info","/native/admin",
                         "/proxy/home/icon","/.well-known/apps","/push_transaction","/login",
                         "/sandbox/reset","/test%2fpath","/a\\b","/events","/sync"])
        fails("invalid "+target,()=>call(w,{...icon,target}),/route/);
    assert.equal(request(w,"tokens","/graphql","{headBlock}").data.headBlock,native.height);
    assert.equal(request(w,"accounts","/common/account-exists?name=alicebob").toString(),"false");
    assert.equal(request(w,"accounts","/common/account-exists?name=carolbob").toString(),"false");
    fails("same account key",()=>w(46,Buffer.from(JSON.stringify({alicebob:a.publicHex,carolbob:a.publicHex}))),/distinct/);
    assert.equal(w(38).serviceRoot,native.serviceRoot);

    const seed=w(46,keys);
    assert.equal(seed.base,native.id);
    assert.equal(seed.height,native.height+1);
    assert.equal(seed.sandbox,true);
    assert.ok(seed.maxBlockSize>0);
    const oversized=Buffer.alloc(seed.maxBlockSize+1);
    fails("oversized push",()=>w(45,oversized),/too large/);
    fails("repeat provisioning",()=>w(46,keys),/phase/);
    fails("publish local fork",()=>w(39),/private/);
    fails("resume verified sync",()=>w(8),/private/);
    assert.equal(request(w,"tokens","/common/checkers").toString("hex"),seed.checkersHex);
    assert.equal(request(w,"tokens","/common/tapos/head").toString("hex"),seed.taposHeadHex);
    for (const name of ["alicebob","carolbob"]) {
        const account=request(w,"accounts","/graphql",'{getAccount(accountName:"'+name+'"){accountNum authService}}');
        assert.equal(account.data.getAccount.authService,"auth-sig");
        const keys=request(w,"auth-sig","/graphql",'{account(name:"'+name+'"){active{key seq} owner{key seq}}}');
        assert.equal(keys.data.account.active.key,keys.data.account.owner.key);
    }
    const token=seed.tokenId;
    // A service that publishes no compiled schema. Branding publishes one from Psibase 125e17e9f8.
    request(w,"setcode","/pql-schema","",undefined,404);
    // The Files service still handles resolve as text while publishing
    // appFolder as PQL. Both routes must work at the same revision.
    const storeRead={account:"ipfs",method:"POST",target:"/graphql",user:"alicebob"};
    const resolve='query { resolve(account: "alicebob", folder: "", path: "/apps/home/preferences") { kind handle contentType encoding } }';
    const text=call(w,{...storeRead,contentType:"application/graphql"},resolve);
    assert.equal(text.info.status,200);
    assert.equal(text.info.compiled,false);
    assert.deepEqual(JSON.parse(text.bytes).data,{resolve:null});
    const envelope=call(w,{...storeRead,contentType:"application/json"},JSON.stringify({query:resolve}));
    assert.equal(envelope.info.compiled,false);
    assert.deepEqual(JSON.parse(envelope.bytes),JSON.parse(text.bytes));
    const grants='{appFolder(user:"alicebob",app:"home"){app granted quota used byDefault ended id}}';
    const grant=request(w,"ipfs","/graphql",grants,"alicebob");
    assert.equal(grant.data.appFolder.granted,true);
    assert.equal(grant.data.appFolder.app,"home");
    assert.equal(grant.data.appFolder.id,"");
    const seeded=w(48);
    fails("unnamed chunk",()=>w(49,Buffer.alloc(16,0xac)),/not the bytes of a chunk/);
    const cacheArg=process.argv.indexOf("--cid-cache");
    const documents=cacheArg<0 ? undefined : checkFiles(w,process.argv[cacheArg+1],seed);
    const cache=cacheArg<0 ? undefined : hydrate(w,process.argv[cacheArg+1]);
    assert.deepEqual(w(48),seeded);
    const before=balances(w,token);
    assert.deepEqual(before,["1000000","0"]);
    for(const viewer of [undefined,"carolbob"])
        assert.match(balance(w,token,"alicebob",viewer).errors[0].message,/permission denied/);

    const query='{address(tokenId:'+token+',trustee:"alicebob",beneficiary:"alicebob",kind:0,tag:0){amount}}';
    const proxied=call(w,{method:"POST",account:"tokens",target:"/graphql",user:"alicebob",via:"home"},query);
    assert.match(JSON.parse(proxied.bytes).errors[0].message,/permission denied/);

    const sign=(key,head,overrides={})=>signAction(key,{
        ...head,headId:head.blockId,...seed.sample,data:hex(seed.sample.data),...overrides
    });
    const stranger=await sign(await newActor(),seed);
    fails("key from outside fork",()=>w(45,stranger),/test keys/);
    const signed=await sign(a,seed);
    const corrupt=signed.slice();
    corrupt[corrupt.length-1]^=1;
    fails("bad signature",()=>w(45,corrupt),/signature invalid/);
    const unrelated=await sign(a,seed,{method:1});
    fails("different method",()=>w(45,unrelated),/unknown service action/);
    const wrong=await sign(b,seed);
    fails("wrong signer",()=>w(45,wrong),/key|sign|auth|claim/i);
    assert.deepEqual(balances(w,token),before);
    const sent=w(45,signed);
    assert.equal(sent.maxBlockSize,seed.maxBlockSize);
    assert.equal(sent.answersHex.length,1);
    const events=(w,user,blockId=sent.blockId)=>w(50,Buffer.from(JSON.stringify({user,blockId})));
    const [anon,alice,carol]=[undefined,"alicebob","carolbob"].map(user=>events(w,user));
    assert.deepEqual(anon.events,sent.events);
    assert.deepEqual(anon.eventServices,["transact"]);
    assert.equal(anon.events.length,1);
    assert.ok(anon.events[0].includes(sent.blockId));
    for(const visitor of [anon,alice,carol]){
        assert.equal(visitor.blockId,sent.blockId);
        assert.equal(visitor.height,sent.height);
        assert.equal(visitor.headTime,sent.headTime);
        assert.equal(visitor.events.at(-1),anon.events[0]);
    }
    assert.deepEqual(alice.eventServices,["tokens","transact"]);
    assert.deepEqual(carol.eventServices,alice.eventServices);
    assert.equal(alice.events.length,3);
    assert.equal(carol.events.length,2);
    assert.equal(alice.events[0],carol.events[0]);
    assert.ok(!carol.events.includes(alice.events[1]));
    fails("stale event cursor",()=>events(w,"alicebob",seed.blockId),/Stale event/);
    fails("unknown visitor",()=>events(w,"prod"),/Unknown test visitor/);
    const journal=hex(sent.journalHex);
    fails("old reference",()=>w(45,signed),/private head/);
    fails("journal as new request",()=>w(45,journal),/a signed test/);
    const after=balances(w,token);
    assert.deepEqual(after,["990000","10000"]);
    const roots=w(48);
    assert.equal(roots.blockId,sent.blockId);
    assert.equal(roots.height,seed.height+1);

    const restored=reopen();
    assert.equal(restored(38).serviceRoot,native.serviceRoot);
    assert.equal(restored(46,keys).blockId,seed.blockId);
    fails("incomplete journal",()=>restored(47,signed),/a signed test/);
    const replay=restored(47,journal);
    assert.equal(replay.id,sent.id);
    assert.equal(replay.blockId,sent.blockId);
    assert.deepEqual(restored(48),roots);
    assert.deepEqual(events(restored),anon);
    assert.deepEqual(events(restored,"alicebob"),alice);
    assert.deepEqual(events(restored,"carolbob"),carol);
    assert.deepEqual(balances(restored,token),after);
    assert.deepEqual(replay.answersHex,sent.answersHex);
    assert.equal(replay.maxBlockSize,seed.maxBlockSize);

    // Install an app not on the default dock, hide a preinstalled app
    // and check the return value from an unrelated read in the middle.
    const initial=myApps(w);
    const preexisting=myApps(w,"carolbob");
    assert.ok(initial.includes("tokens") && !initial.includes("verify-384"));
    const install=store("add","verify-384","alicebob");
    const refresh=store("refresh","alicebob","alicebob");
    const hide=store("remove","tokens","alicebob");
    const approve=(head,...actions)=>signActions(a,{...head,headId:head.blockId,actions});
    const conflict=await approve(sent,install,store("remove","tokens","carolbob"));
    fails("unauthorized second sender",()=>w(45,conflict),/auth|signature/i);
    const collision=await approve(sent,install,install);
    fails("duplicate installation",()=>w(45,collision),/already/);
    // A transaction with a successful first action and a rejected second
    // action must roll back both balances and previously buffered events.
    const transfer={...seed.sample,data:hex(seed.sample.data)};
    const bad=await approve(sent,transfer,store("add","tokens","alicebob"));
    fails("rollback after transfer",()=>w(45,bad),/already/);
    assert.deepEqual(myApps(w),initial);
    assert.deepEqual(myApps(w,"carolbob"),preexisting);
    assert.deepEqual(w(48),roots);
    assert.deepEqual(balances(w,token),after);
    assert.deepEqual(events(w,"alicebob"),alice);

    const changed=w(45,await approve(sent,install,refresh,hide));
    assert.deepEqual(changed.answersHex,["","00",""]);
    const installed=myApps(w);
    assert.ok(installed.includes("verify-384") && !installed.includes("tokens"));
    assert.deepEqual(myApps(w,"carolbob"),preexisting);
    const mine=events(w,"alicebob",changed.blockId);
    assert.ok(mine.eventServices.includes("appstore"));
    const applied=restored(47,hex(changed.journalHex));
    assert.equal(applied.blockId,changed.blockId);
    assert.deepEqual(applied.answersHex,changed.answersHex);
    assert.deepEqual(restored(48),w(48));
    assert.deepEqual(myApps(restored),installed);
    assert.deepEqual(events(restored,"alicebob",applied.blockId),mine);
    // Show the preinstalled app again, remove the added app and move a
    // token in a single atomic transaction after reopening the database.
    const continuation=restored(45,await approve(applied,
        store("remove","verify-384","alicebob"),store("add","tokens","alicebob"),transfer));
    assert.equal(continuation.height,roots.height+2);
    assert.equal(continuation.answersHex.length,3);
    assert.deepEqual(continuation.answersHex.slice(0,2),["",""]);
    assert.match(continuation.answersHex[2],/^[a-f0-9]{16}$/);
    assert.deepEqual(myApps(restored),initial);
    assert.equal(w(47,hex(continuation.journalHex)).blockId,continuation.blockId);
    assert.deepEqual(restored(48),w(48));
    fails("expired event cursor",()=>events(restored,"alicebob"),/Stale event/);
    assert.deepEqual(balances(restored,token),["980000","20000"]);
    // Pinned ipfs::Wrapper::pack_from vectors for the same two actions
    // as the Files plugin's write_actions. Use a synthetic payload here.
    const payload=Buffer.from("local-settings-test");
    const cid="bafkreieod3ovv2ffhx3q3cy26eybotjafm2p4tuy5ubsfoigexqjyg7fce";
    const ipfs=(method,data)=>({sender:seed.sample.sender,service:1682907944808611840n,method,data});
    const put=ipfs(1972379706435043328n,Buffer.concat([
        hex("05000000050000000004000000240000008e1edd5ae8a53df70d8b1af130174d202b34fe4e98ed0322b90625e09c1be51124000000"),payload]));
    const link=ipfs(7907008942822129664n,Buffer.concat([
        hex("100000000000000000182c3c100000001b000000"),Buffer.from("preferences"+cid)]));
    const saved=w(45,await approve(continuation,put,link));
    assert.deepEqual(saved.answersHex,["",""]);
    const journaled=restored(47,hex(saved.journalHex));
    assert.equal(journaled.blockId,saved.blockId);
    assert.deepEqual(restored(48),w(48));
    for(const host of [w,restored]){
        const folder=request(host,"ipfs","/graphql",grants,"alicebob").data.appFolder;
        assert.ok(Number(folder.used)>=payload.length); // Includes folder metadata.
        const read=call(host,{...storeRead,contentType:"application/graphql"},resolve);
        assert.equal(read.info.compiled,false);
        assert.equal(JSON.parse(read.bytes).data.resolve.handle,cid);
        const tiers=call(host,{...storeRead,contentType:"application/graphql"},'query { tiers(handles: ["'+cid+'"]) }');
        assert.deepEqual(JSON.parse(tiers.bytes).data.tiers,[0]);
        const chunk=call(host,{...storeRead,contentType:"application/x-ipfs-chunk"},cid);
        assert.equal(chunk.info.status,200);
        assert.ok(chunk.bytes.equals(payload));
    }
    return {token,before,after,cache,documents,roots,reloaded:true,continuedAt:saved.height,
        files:{cid,bytes:payload.length},
        appStore:{initial,installed,restored:myApps(w),answers:changed.answersHex},
        maxBlockSize:changed.maxBlockSize,
        eventCounts:{public:anon.events.length,from:alice.events.length,to:carol.events.length},
        transactionBytes:signed.length,journalBytes:journal.length,rejected};
}
