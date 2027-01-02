// Bundle the *test* adapter from the same checkout used to build the browser
// validator. This never changes the chain's Supervisor, the compiler, or a CID.
// Build inputs: esbuild 0.28.2, @noble/curves 1.9.7 and @noble/hashes 1.8.0.
// Node and these packages are build tools only. No network module loads at runtime.
import {resolve, dirname, join, basename} from "node:path";
import {fileURLToPath, pathToFileURL} from "node:url";
import {createRequire} from "node:module";
import {readFileSync,readdirSync,realpathSync,cpSync,mkdtempSync,mkdirSync,rmSync} from "node:fs";
import {tmpdir} from "node:os";
import {execFileSync} from "node:child_process";
const here=dirname(fileURLToPath(import.meta.url));
const [, , given, outfile, modules]=process.argv;
if (!given || !outfile) throw Error("Usage: node build-test-host.mjs PSIBASE_SOURCE OUTPUT_JS [NODE_MODULES]");
const checkout=realpathSync(given);
const source=resolve(checkout,"packages/user");
const supervisor=join(source,"Supervisor/ui/src");
const common=join(source,"CommonApi/common/packages/common-lib/src");
const paths=modules?[resolve(modules)]:[];
const esbuild=createRequire(import.meta.url)(modules?join(paths[0],"esbuild"):"esbuild");
const scratch=mkdtempSync(join(tmpdir(),"psinodew-host-"));
try {
// Use the pin's own PSIO query preparation, isolated from the source tree.
const psio=resolve(checkout,"external/psio/js");
mkdirSync(join(scratch,"tools"));
cpSync(join(psio,"tools/pql-prepare.mjs"),join(scratch,"tools/pql-prepare.mjs"));
cpSync(join(psio,"package.json"),join(scratch,"package.json"));
await esbuild.build({entryPoints:[join(psio,"src/pql-prepare.ts")],outfile:join(scratch,"dist/pql-prepare.js"),
    bundle:true,platform:"node",target:"node20",format:"esm",nodePaths:paths});
// The pin's own sets of queries, each prepared by the pin's own step into this run's scratch:
// the Vault page's (its module exports the list) and the page host's (the list in its module,
// which is not exported, is read as text). Queries in a folder that no set names are refused.
const {VAULT_SETS}=await import(pathToFileURL(join(source,"Vault/ui/prepare-queries.mjs")).href);
const listed=readFileSync(join(source,"Supervisor/ui/prepare-queries.mjs"),"utf8");
const sets=[...VAULT_SETS.map(({schema,queries,generated})=>({schema,queries,generated})),
    ...[...listed.matchAll(/\{\s*schema:\s*"([^"]+)",\s*folder:\s*"([^"]*)"/g)].map(([,schema,folder])=>({
        schema:resolve(checkout,schema),queries:join(supervisor,"queries",folder),generated:join(supervisor,"generated",folder)}))];
const asked=[join(supervisor,"queries"),...readdirSync(join(supervisor,"queries"),{withFileTypes:true})
    .filter(entry=>entry.isDirectory()).map(entry=>join(supervisor,"queries",entry.name))]
    .filter(folder=>readdirSync(folder).some(name=>name.endsWith(".graphql")));
for (const folder of asked)
    if (!sets.some(set=>set.queries===folder)) throw Error(`The pin's page host lists no schema for its queries in ${folder}.`);
sets.forEach((set,index)=>{
    set.out=join(scratch,"generated",String(index));
    execFileSync(process.execPath,[resolve(checkout,"packages/prepare-page-queries.mjs"),
        "--tool",join(scratch,"tools/pql-prepare.mjs"),"--schema",set.schema,
        "--queries",set.queries,"--out",set.out,"--stamp",join(scratch,`queries-${index}.stamp`)]);
});
await esbuild.build({
    entryPoints:[join(here,"test-host.ts")], outfile, platform:"browser", target:"es2022", bundle:true,
    minify:true, format:"esm", nodePaths:paths,
    alias:{
        "psibase-codec":resolve(checkout,"packages/shared-ui/lib/account-codec.ts"),
        "psio/pql-runtime":join(psio,"src/pql-runtime.ts"),
        "@psibase/common-lib/messaging":join(common,"messaging/index.ts"),
        "@psibase/common-lib/rpc":join(common,"rpc.ts"),
        "psibase-host":join(supervisor,"host")
    },
    plugins:[{
        name:"psinodew-test-accounts",
        setup(build) {
            build.onResolve({filter:/^\.\/deps$/},a=>a.importer===join(supervisor,"host/frame.ts")?{path:join(here,"test-events.ts")}:null);
            build.onLoad({filter:/\/host\/codec\.ts$/},a=>({
                loader:"ts",contents:readFileSync(a.path,"utf8")+"\nexport {EventSocketRequest,EventSocketMessage};"
            }));
            build.onResolve({filter:/^@psibase\/common-lib$/},()=>({path:"common",namespace:"common"}));
            build.onLoad({filter:/.*/,namespace:"common"},()=>({contents:'export * as transactionBytes from "./transaction-bytes.ts"; export {siblingUrl} from "./rpc.ts"; export {takeDockPreferences} from "./dock.ts";',resolveDir:common}));
            build.onResolve({filter:/\.pql$/},a=>{
                const wanted=resolve(a.resolveDir,a.path);
                const set=sets.find(set=>set.generated===dirname(wanted));
                return set?{path:join(set.out,basename(wanted)+".ts")}:null;
            });
            // The frame receives a sandbox session instead of reading a real
            // key store. Run it in the supported ?host=frame test mode.
            build.onResolve({filter:/^\.\/session-reader$/},a=>a.importer===join(supervisor,"host/frame.ts")?{path:join(here,"test-session.ts")}:null);
            build.onResolve({filter:/^\.\/worker\.ts\?worker&url$/},()=>({path:"no-shared-worker",namespace:"local"}));
            build.onLoad({filter:/.*/,namespace:"local"},()=>({contents:'export default null;'}));
        }
    }]
});

} finally { rmSync(scratch,{recursive:true,force:true}); }
