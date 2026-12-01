use std::collections::VecDeque;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, atomic::{AtomicBool, AtomicU64, Ordering}};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use serde_json::{Value, json};
use crate::stack_replay::{self, Evidence, Frame, Page, Phase, Role, RoleEvidence, Status, Thread};
#[path="hitch_detector.rs"] mod detector;
const CAPACITY:usize=256;
static STATE:OnceLock<Arc<State>>=OnceLock::new();
static STARTED:AtomicBool=AtomicBool::new(false);
static PROVIDER:OnceLock<fn()->Vec<(String,String)>>=OnceLock::new();
#[derive(serde::Deserialize)]
pub struct Config {
    pub process_id:u32, pub process_birth_filetime:u64, pub process_birth_utc:String,
    pub executable_path:PathBuf, pub executable_sha256:String, pub log_root:PathBuf,
    pub stack_script:PathBuf, pub qpc_frequency:u64,
}
struct State {frames:Mutex<VecDeque<(u64,u64,u32)>>,dropped:AtomicU64,manual:AtomicU64,ready:AtomicBool,alive:AtomicBool}
impl State {
    fn new()->Self{Self{frames:Mutex::new(VecDeque::with_capacity(CAPACITY)),dropped:AtomicU64::new(0),manual:AtomicU64::new(0),ready:AtomicBool::new(false),alive:AtomicBool::new(true)}}
    fn offer(&self,value:(u64,u64,u32)){
        if !self.alive.load(Ordering::Relaxed){return;}
        if let Ok(mut q)=self.frames.try_lock(){if q.len()<CAPACITY{q.push_back(value);return;}}
        self.dropped.fetch_add(1,Ordering::Relaxed);
    }
}
pub fn set_state_provider(provider:fn()->Vec<(String,String)>){let _=PROVIDER.set(provider);}
pub fn start(config:Config)->io::Result<bool>{
    if !["VICTORY_HITCH_SNAPSHOTS","VICTORY_STACK_REPLAY","VICTORY_PANIC_CAPTURE"].iter().any(|k|std::env::var_os(k).is_some_and(|v|v=="1")){return Ok(false);}
    if config.process_id!=std::process::id()||config.process_birth_filetime==0||config.qpc_frequency==0||!config.log_root.is_absolute()||!config.stack_script.is_absolute()||!config.stack_script.is_file()||!config.executable_path.is_absolute()||config.executable_sha256.len()!=64||!config.executable_sha256.bytes().all(|b|b.is_ascii_hexdigit()){return Err(io::Error::other("invalid capture identity/path/clock"));}
    if STARTED.swap(true,Ordering::AcqRel){return Err(io::Error::other("capture worker already started"));}
    let state=Arc::new(State::new());let worker=state.clone();
    std::thread::Builder::new().name("hitch-snapshot".into()).spawn(move||{if let Err(e)=run(config,worker.clone()){tracing::warn!(error=%e,"thread_snapshot=failed");}worker.ready.store(false,Ordering::Release);worker.alive.store(false,Ordering::Release);})?;
    let _=STATE.set(state);Ok(true)
}
pub fn frame(frame:u64,qpc:u64,tid:u32){if let Some(s)=STATE.get(){s.offer((frame,qpc,tid));}}
pub fn worker_ready()->bool{STATE.get().is_some_and(|s|s.ready.load(Ordering::Acquire))}
pub fn request_manual()->bool{let Some(s)=STATE.get().filter(|s|s.alive.load(Ordering::Acquire))else{return false;};let Some(q)=clock()else{return false;};s.manual.compare_exchange(0,q,Ordering::AcqRel,Ordering::Relaxed).is_ok()}
fn clock()->Option<u64>{
    #[cfg(windows)]{#[link(name="kernel32")]unsafe extern "system"{fn QueryPerformanceCounter(v:*mut i64)->i32;}let mut v=0;if unsafe{QueryPerformanceCounter(&mut v)}!=0&&v>0{return Some(v as u64);}}
    None
}
fn chord_edge(was:&mut bool,down:bool,foreground:bool)->bool{let pressed=down&&!*was;*was=down;pressed&&foreground}
fn manual_key(was:&mut bool,pid:u32)->bool{
    #[cfg(windows)]{#[link(name="user32")]unsafe extern "system"{fn GetAsyncKeyState(key:i32)->i16;fn GetForegroundWindow()->*mut std::ffi::c_void;fn GetWindowThreadProcessId(window:*mut std::ffi::c_void,pid:*mut u32)->u32;}
        let mut foreground=0;let down=unsafe{GetAsyncKeyState(0x11)<0&&GetAsyncKeyState(0x10)<0&&GetAsyncKeyState(0x77)<0};unsafe{GetWindowThreadProcessId(GetForegroundWindow(),&mut foreground);};return chord_edge(was,down,foreground==pid);
    }
    #[cfg(not(windows))]{let _=(was,pid);false}
}
fn setting(k:&str,d:u64,min:u64,max:u64)->u64{std::env::var(k).ok().and_then(|v|v.parse().ok()).filter(|v|(min..=max).contains(v)).unwrap_or(d)}
fn utc_ms()->u128{SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis()}
fn write_json(path:&Path,value:&impl serde::Serialize)->io::Result<()>{serde_json::to_writer_pretty(std::fs::OpenOptions::new().write(true).create_new(true).open(path)?,value).map_err(io::Error::other)}
fn read_json(path:&Path)->io::Result<Value>{let f=std::fs::File::open(path)?;if f.metadata()?.len()>4*1024*1024{return Err(io::Error::other("stack document exceeds4MiB"));}serde_json::from_reader(f).map_err(io::Error::other)}
fn failure_document(c:&Config,reason:&str)->Value{json!({"schemaVersion":3,"process":{"processId":c.process_id,"startedAtUtc":c.process_birth_utc,"executableName":c.executable_path.file_name().and_then(|name|name.to_str()).unwrap_or_default(),"executableSha256":c.executable_sha256},"summary":{"status":"not-captured","reason":reason,"threadCount":0,"expectedThreadCount":null,"partialThreadCount":0,"resolvedNativeFrameCount":0,"unresolvedNativeFrameCount":0,"gameRelativeFrameCount":0,"unmappedFrameCount":0,"symbolizationStatus":"not captured"},"threads":[],"captureTiming":{"timestampCounterTicksPerSecond":c.qpc_frequency},"symbolFiles":[],"technicalDetails":{"errors":[reason],"note":"No thread stack was captured."}})}
fn failure(path:&Path,c:&Config,reason:&str)->io::Result<()>{if path.exists(){return Ok(());}write_json(path,&failure_document(c,reason))}
fn send(child:&mut Child,value:Value)->io::Result<()>{let input=child.stdin.as_mut().ok_or_else(||io::Error::other("helper stdin absent"))?;serde_json::to_writer(&mut *input,&value).map_err(io::Error::other)?;input.write_all(b"\n")?;input.flush()}
fn number(value:&Value)->Option<u64>{value.as_u64().or_else(||value.as_str().and_then(|s|u64::from_str_radix(s.strip_prefix("0x").or_else(||s.strip_prefix("0X")).unwrap_or(s),16).ok()))}
fn page(c:&Config,id:u64,phase:Phase,d:&Value)->Page{
    let mut rows:Vec<_>=d["threads"].as_array().into_iter().flatten().collect();
    rows.sort_by_key(|t|match t["role"].as_str(){Some("main")=>0,Some("render")=>1,Some("input")=>2,Some("worker")=>3,Some("relay")=>4,Some("window")=>5,_=>99});
    let frequency=d["captureTiming"]["timestampCounterTicksPerSecond"].as_u64().filter(|frequency|*frequency>0).or(Some(c.qpc_frequency).filter(|frequency|*frequency>0));
    Page::new(id,phase,d["captureTiming"]["captureStartedTimestampCounter"].as_u64(),frequency,rows.into_iter().map(|t|{
        let role=match t["role"].as_str(){Some("main")=>Role::Main,Some("render")=>Role::Render,Some("input")=>Role::Input,Some("worker")=>Role::Worker,Some("relay")=>Role::Relay,Some("window")=>Role::Window,_=>Role::Unknown};
        let frames=t["frames"].as_array().into_iter().flatten().map(|f|match(number(&f["moduleRelativeOffset"]),f["moduleName"].as_str()){
            (Some(rva),Some(module))if f["isGameFrame"].as_bool()==Some(true)=>Frame::game(module,rva),
            (Some(rva),Some(module))=>{
                let offset=f["functionDisplacement"].as_u64().unwrap_or(0);
                let function=f["functionName"].as_str().filter(|_|f["symbolStatus"].as_str()==Some("resolved function"));
                let line=f["sourceLineNumber"].as_u64().and_then(|line|u32::try_from(line).ok());
                Frame::native_with_source(module,rva,function,offset,f["sourceFileName"].as_str(),line)
            },_=>Frame::unavailable()});
        let complete=t["coverage"]["status"].as_str()==Some("end-observed");
        let available=t["frames"].as_array().is_some_and(|f|!f.is_empty());
        let role_evidence=match t["roleEvidence"].as_str(){Some("captured-name/source-producer")=>RoleEvidence::CapturedName,Some(value)if value.starts_with("controller-provided-TID-map")=>RoleEvidence::SourceMapping,Some("inferred")=>RoleEvidence::Inferred,_=>RoleEvidence::Unknown};
        let tid=t["threadId"].as_u64().and_then(|tid|u32::try_from(tid).ok()).unwrap_or(0);
        Thread::new(tid,None,role,if role==Role::Unknown{RoleEvidence::Unknown}else{role_evidence},if !available{Evidence::Unavailable}else if complete{Evidence::SnapshotStack}else{Evidence::UnwindPartial},if !available{Status::Missing}else if complete{Status::Complete}else{Status::Partial},frames).with_captured_at_utc(t["capturedAtUtc"].as_str())
    }))
}
fn summary_value(value:&Value)->String{match value{Value::Null=>"unavailable".to_owned(),Value::String(value)=>value.clone(),value=>value.to_string()}}
fn package_summary(c:&Config,document:&Value)->String{let summary=&document["summary"];format!("Manual capture process ID {} started {}\nReadable thread stacks: threads.json\n{} threads, {} partial stacks; maximum thread pause {} milliseconds\nNative symbols: {}\nSee manifest.json for exact clocks, screenshot and explicit unavailable state/history.\n",c.process_id,c.process_birth_utc,summary_value(&summary["threadCount"]),summary_value(&summary["partialThreadCount"]),summary_value(&summary["maxThreadPauseMilliseconds"]),summary_value(&summary["symbolizationStatus"]))}
fn screenshot(c:&Config,folder:&Path)->Value{
    let Some(parent)=c.stack_script.parent()else{return json!({"status":"unavailable"});};let script=parent.join("capture-motion.ps1");
    if !script.is_file(){return json!({"status":"unavailable","reason":"canonical screenshot helper absent"});}
    let shell=PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(||"C:\\Windows".into())).join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let mut command=Command::new(shell);#[cfg(windows)]{use std::os::windows::process::CommandExt;command.creation_flags(0x0800_0000);}
    let before=clock();let output=folder.join("image");
    let child=command.args(["-NoProfile","-NonInteractive","-ExecutionPolicy","Bypass","-File"]).arg(script).arg("-TargetProcessId").arg(c.process_id.to_string()).arg("-ExpectedBirthUtc").arg(&c.process_birth_utc).arg("-ExpectedExecutable").arg(&c.executable_path).arg("-ExpectedSha256").arg(&c.executable_sha256).arg("-OutputDirectory").arg(&output).arg("-StillPng").stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    match child{Ok(mut child)=>{let began=Instant::now();loop{match child.try_wait(){Ok(Some(status))=>return json!({"status":if status.success(){"captured"}else{"refused-or-failed"},"exit":status.code(),"beforeQpc":before,"afterQpc":clock(),"path":output}),Err(e)=>return json!({"status":"failed","error":e.to_string()}),_=>{}}if began.elapsed()>Duration::from_secs(10){let _=child.kill();let _=child.wait();return json!({"status":"timeout","beforeQpc":before,"afterQpc":clock()});}std::thread::sleep(Duration::from_millis(20));}},Err(e)=>json!({"status":"failed","error":e.to_string()})}
}
fn package(c:&Config,folder:&Path,trigger:u64,requested_at:u128,document:&Value)->io::Result<()>{
    let before=clock();let fields=PROVIDER.get().map(|f|f());let after=clock();
    write_json(&folder.join("render-state.json"),&json!({"schema":1,"beforeQpc":before,"afterQpc":after,"qpcFrequency":c.qpc_frequency,"status":if fields.is_some(){"available-scalars-only"}else{"unavailable"},"fields":fields,"limits":"Independent counter reads; not atomic bindings, resources or GPU state."}))?;
    write_json(&folder.join("texture-cache.json"),&json!({"schema":1,"status":"unavailable","reason":"No qualified per-texture cache inventory provider; aggregate shader/PSO counters are in render-state."}))?;
    let history=crate::hitch_history::snapshot(Some(trigger.saturating_sub(c.qpc_frequency.saturating_mul(5))),1024);
    write_json(&folder.join("streaming-history.json"),&history)?;
    let mut logs=json!({"status":"unavailable","reason":"effective log file not provided"});
    if let Some(path)=std::env::var_os("VICTORY_LOG_FILE").map(PathBuf::from){let before=clock();match std::fs::File::open(&path){Ok(mut f)=>{let len=f.metadata()?.len();f.seek(SeekFrom::Start(len.saturating_sub(256*1024)))?;let mut out=std::fs::File::create(folder.join("runtime-tail.log"))?;let copied=io::copy(&mut f.take(256*1024),&mut out)?;logs=json!({"status":"copied-tail","path":path,"bytes":copied,"beforeQpc":before,"afterQpc":clock(),"prefixTruncated":len>256*1024});},Err(e)=>logs=json!({"status":"failed","error":e.to_string()})}}
    let image=screenshot(c,folder);
    write_json(&folder.join("manifest.json"),&json!({"schema":3,"kind":"manual-panic","pid":c.process_id,"birthUtc":c.process_birth_utc,"executable":c.executable_path,"sha256":c.executable_sha256,"requestedUtcEpochMs":requested_at,"triggerQpc":trigger,"qpcFrequency":c.qpc_frequency,"threadSummary":document["summary"],"threads":"threads.json","renderState":"render-state.json","textureCache":"texture-cache.json","streamingHistory":"streaming-history.json","failureEvents":{"status":"unavailable","reason":"No process-birth-qualified failure-log path registered"},"limits":{"manualCooldownSeconds":10,"manualCount":20,"autoHitches":3,"preTriggerStackHistory":false},"log":logs,"image":image,"coverage":"Partial package: components have independent post-trigger timestamps. No ETW, pre-trigger stack history, GPU readback, full memory dump or inferred asset outcome."}))?;
    std::fs::write(folder.join("summary.txt"),package_summary(c,document))?;
    tracing::warn!(path=%folder.display(),qpc=trigger,"panic_capture=written");Ok(())
}
#[derive(Clone)]enum Job{Auto(Phase),Manual{folder:PathBuf,qpc:u64,utc:u128},Resolve}
struct Pending{path:PathBuf,job:Job,sent:Instant}
struct Burst{id:u64,frame:u64,trigger:u64,started:Instant,onset:bool,growth:bool,recovery:bool,ended:bool,paths:Vec<(Phase,PathBuf)>}
fn run(c:Config,state:Arc<State>)->io::Result<()>{
    let root=c.log_root.join("hitches");std::fs::create_dir_all(&root)?;
    let shell=PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(||"C:\\Windows".into())).join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let mut command=Command::new(shell);#[cfg(windows)]{use std::os::windows::process::CommandExt;command.creation_flags(0x0800_0000);}
    let identity=json!({"pid":c.process_id,"birth":c.process_birth_utc,"image":c.executable_path,"sha256":c.executable_sha256,"output_root":root,"symbols":std::env::var_os("VICTORY_STACK_SYMBOLS")});
    let mut child=command.args(["-NoProfile","-NonInteractive","-ExecutionPolicy","Bypass","-File"]).arg(&c.stack_script).arg("-Worker").env("VICTORY_THREAD_SNAPSHOT_CONFIG",identity.to_string()).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let output=child.stdout.take().ok_or_else(||io::Error::other("snapshot stdout absent"))?;let(tx,rx)=std::sync::mpsc::sync_channel(8);
    std::thread::Builder::new().name("snapshot-replies".into()).spawn(move||{let mut r=io::BufReader::new(output);loop{let mut line=Vec::with_capacity(1024);match r.by_ref().take(8193).read_until(b'\n',&mut line){Ok(0)|Err(_)=>break,_=>{}}if line.len()>8192{break;}if let Ok(v)=serde_json::from_slice::<Value>(&line){if tx.try_send(v).is_err(){break;}}}})?;
    let mut options=detector::Config::new(c.qpc_frequency);options.absolute_ms=setting("VICTORY_HITCH_ABSOLUTE_MS",100,100,60000);options.relative_per_mille=setting("VICTORY_HITCH_RELATIVE_PER_MILLE",2000,1000,100000)as u32;options.cooldown_ms=setting("VICTORY_HITCH_COOLDOWN_SECONDS",60,0,3600)*1000;options.max_captures=setting("VICTORY_HITCH_MAX_CAPTURES",3,1,3)as u32;
    let mut detector=detector::Detector::new(options,detector::Process{pid:c.process_id,birth_filetime:c.process_birth_filetime}).map_err(|_|io::Error::other("detector config"))?;
    let automatic=["VICTORY_HITCH_SNAPSHOTS","VICTORY_STACK_REPLAY"].iter().any(|k|std::env::var_os(k).is_some_and(|v|v=="1"));
    let began=Instant::now();let mut pending:Option<Pending>=None;let mut burst:Option<Burst>=None;let(mut previous,mut lost,mut id)=(None,0,0u64);let(mut key_down,mut manual_count,mut manual_last)=(false,0u32,None::<Instant>);let mut manual_wait=None;
    let result=(||->io::Result<()>{loop{
        for reply in rx.try_iter(){match reply["state"].as_str(){Some("ready")=>state.ready.store(true,Ordering::Release),Some("captured")=>{if let Some(done)=pending.take(){match done.job{Job::Auto(phase)=>{if let Some(b)=burst.as_mut(){b.paths.push((phase,done.path));}},Job::Manual{folder,qpc,utc}=>{let d=read_json(&done.path).unwrap_or_else(|error|json!({"summary":{"status":"raw-artifact-only","reason":error.to_string()},"threads":[]}));if let Err(error)=package(&c,&folder,qpc,utc,&d){let _=write_json(&folder.join("capture-error.json"),&json!({"status":"partial","error":error.to_string(),"threads":"threads.json"}));tracing::warn!(path=%folder.display(),%error,"panic_capture=partial");}let _=stack_replay::publish(id,[page(&c,id,Phase::Manual,&d)]);},Job::Resolve=>{}}}state.ready.store(true,Ordering::Release);},Some("resolved")=>{pending=None;if let Some(b)=burst.take(){let pages=b.paths.iter().filter_map(|(phase,path)|read_json(path).ok().map(|d|page(&c,b.id,*phase,&d)));let _=stack_replay::publish(b.id,pages);}state.ready.store(true,Ordering::Release);},Some("failed")=>return Err(io::Error::other(reply["reason"].as_str().unwrap_or("helper failed"))),_=>{}}}
        if let Some(status)=child.try_wait()?{return Err(io::Error::other(format!("helper exit{status}")));}
        if let Some(p)=&pending{if p.sent.elapsed()>Duration::from_secs(5){failure(&p.path,&c,"helper deadline; disarmed, waiting for safe resume/exit")?;return Err(io::Error::other("helper deadline"));}}
        if !state.ready.load(Ordering::Acquire)&&pending.is_none()&&began.elapsed()>Duration::from_secs(25){return Err(io::Error::other("helper initialization deadline"));}
        if manual_key(&mut key_down,c.process_id){if let Some(q)=clock(){let _=state.manual.compare_exchange(0,q,Ordering::AcqRel,Ordering::Relaxed);}}
        let manual=state.manual.swap(0,Ordering::AcqRel);if manual>0{if manual_count>=20||manual_last.is_some_and(|at|at.elapsed()<Duration::from_secs(10)){tracing::warn!("panic_capture=refused reason=cooldown_or_20_capture_quota");}else{manual_wait=Some((manual,utc_ms()));}}
        let drops=state.dropped.load(Ordering::Relaxed);if drops!=lost{let _=detector.note_loss(drops-lost);lost=drops;previous=None;}
        let offered=state.frames.lock().map_err(|_|io::Error::other("snapshot queue poisoned"))?.pop_front();
        let observed=if let Some((frame,qpc,tid))=offered{if let Some((old,at,thread))=previous.replace((frame,qpc,tid)){Some((detector::Sample{frame:old,last_qpc:Some(at),current_qpc:Some(qpc),thread_id:thread},true))}else{None}}else{previous.map(|(frame,qpc,tid)|(detector::Sample{frame,last_qpc:Some(qpc),current_qpc:clock(),thread_id:tid},false))};
        if automatic { if let Some((sample,completed))=observed{if let Some(e)=detector.observe(sample,completed).event{if e.request_capture&&burst.is_none()&&pending.is_none()&&manual_wait.is_none(){id+=1;burst=Some(Burst{id,frame:e.frame,trigger:e.current_qpc,started:Instant::now(),onset:false,growth:false,recovery:false,ended:e.kind==detector::Kind::End,paths:Vec::with_capacity(3)});}if let Some(b)=burst.as_mut(){if e.frame==b.frame&&e.kind==detector::Kind::End{b.ended=true;}}}} }
        if pending.is_none()&&state.ready.load(Ordering::Acquire){
            if let Some(b)=burst.as_mut(){
                if(b.ended&&b.recovery)||b.started.elapsed()>Duration::from_secs(10)||manual_wait.is_some(){send(&mut child,json!({"command":"resolve"}))?;state.ready.store(false,Ordering::Release);pending=Some(Pending{path:root.join(format!("resolve-{}.json",b.id)),job:Job::Resolve,sent:Instant::now()});}
                else{let phase=if b.ended&&!b.recovery{b.recovery=true;Some(Phase::Recovery)}else if !b.onset{b.onset=true;Some(Phase::Onset)}else if !b.growth&&b.started.elapsed()>=Duration::from_millis(200){b.growth=true;Some(Phase::Growth)}else{None};if let Some(phase)=phase{let path=root.join(format!("{}-{}-{}-{}.json",utc_ms(),c.process_id,b.id,phase.label()));send(&mut child,json!({"command":"snapshot","id":format!("{}-{}",b.id,phase.label()),"path":path,"qpc":b.trigger,"frame":b.frame,"primary":true,"raw":true,"phase":phase.label()}))?;state.ready.store(false,Ordering::Release);pending=Some(Pending{path,job:Job::Auto(phase),sent:Instant::now()});}}
            }else if let Some((qpc,utc))=manual_wait.take(){manual_count+=1;manual_last=Some(Instant::now());id+=1;let folder=root.join(format!("{utc}-{}-manual-{id}",c.process_id));std::fs::create_dir(&folder)?;let path=folder.join("threads.json");send(&mut child,json!({"command":"snapshot","id":format!("manual-{id}"),"path":path,"qpc":qpc,"primary":false,"raw":false,"phase":"MANUAL"}))?;state.ready.store(false,Ordering::Release);tracing::warn!(path=%folder.display(),qpc,"panic_capture=requested");pending=Some(Pending{path,job:Job::Manual{folder,qpc,utc},sent:Instant::now()});}
        }
        if offered.is_none(){std::thread::sleep(Duration::from_millis(10));}
    }})();
    drop(child.stdin.take());state.ready.store(false,Ordering::Release);state.alive.store(false,Ordering::Release);
    if pending.is_some(){tracing::warn!("thread_snapshot=disarmed awaiting_helper_resume_and_exit");let _=child.wait();return result;}
    let until=Instant::now()+Duration::from_secs(3);while child.try_wait()?.is_none(){if Instant::now()>=until{child.kill()?;let _=child.wait();break;}std::thread::sleep(Duration::from_millis(20));}result
}
#[cfg(test)]mod tests{
    use super::*;
    fn config()->Config{Config{process_id:1,process_birth_filetime:1,process_birth_utc:"2026-11-28T12:00:00.0000000Z".into(),executable_path:"C:\\fixture\\victory.exe".into(),executable_sha256:"0".repeat(64),log_root:"x".into(),stack_script:"x".into(),qpc_frequency:1000}}
    #[test]fn producer_is_bounded_and_nonblocking(){let s=State::new();for i in 0..CAPACITY+7{s.offer((i as u64,1,2));}assert_eq!(s.frames.lock().unwrap().len(),CAPACITY);assert_eq!(s.dropped.load(Ordering::Relaxed),7);let g=s.frames.lock().unwrap();s.offer((999,1,2));assert_eq!(s.dropped.load(Ordering::Relaxed),8);drop(g);s.alive.store(false,Ordering::Release);s.offer((1000,1,2));assert_eq!(s.dropped.load(Ordering::Relaxed),8);}
    #[test]fn manual_chord_is_foreground_and_edge_only(){let mut was=false;assert!(!chord_edge(&mut was,true,false));assert!(!chord_edge(&mut was,true,true));assert!(!chord_edge(&mut was,false,true));assert!(chord_edge(&mut was,true,true));assert!(!chord_edge(&mut was,true,true));}
    #[test]fn game_frames_never_publish_symbols_or_absolute_pc(){let d=json!({"schemaVersion":3,"threads":[{"threadId":7,"role":"main","coverage":{"status":"partial"},"frames":[{"isGameFrame":true,"moduleName":"C:\\secret\\title.dll","moduleRelativeOffset":"0x00000099","instructionAddress":"0x0000000140000099","functionName":"DO_NOT_SHOW","symbolStatus":"resolved function"}]}]});let p=page(&config(),1,Phase::Onset,&d);assert_eq!(p.threads()[0].frames()[0].label(),"title.dll+0x00000099");}
    #[test]fn schema3_uses_qualified_functions_source_lines_and_individual_capture_time(){
        let captured="2026-11-28T12:00:01.1234567Z";
        let d=json!({"schemaVersion":3,"captureTiming":{"captureStartedTimestampCounter":777,"timestampCounterTicksPerSecond":10000000},"threads":[{"threadId":9,"threadName":"victory-submit","role":"render","roleEvidence":"captured-name/source-producer","capturedAtUtc":captured,"coverage":{"status":"partial","stopReason":"copied-stack-or-unwind-gap"},"frames":[{"moduleName":"C:\\private\\victory.exe","moduleRelativeOffset":"0x00001234","functionName":"State::bind","functionDisplacement":4,"sourceFileName":"C:\\private\\src\\draw.rs","sourceLineNumber":1772,"symbolStatus":"resolved function","isGameFrame":false},{"moduleName":"ntdll.dll","moduleRelativeOffset":"0x000c9c6c","functionName":"RtlUserThreadStart","functionDisplacement":44,"symbolStatus":"resolved function","isGameFrame":false},{"moduleName":"ntdll.dll","moduleRelativeOffset":"0x00000080","functionName":"NearestOnly","symbolStatus":"native function unresolved","isGameFrame":false}]}]});
        let p=page(&config(),3,Phase::Growth,&d);let thread=&p.threads()[0];
        assert_eq!((p.sample_qpc,p.qpc_frequency),(Some(777),Some(10000000)));
        assert_eq!((thread.tid,thread.sample_qpc,thread.captured_at_utc.as_deref()),(9,None,Some(captured)));
        assert_eq!((thread.role,thread.role_evidence,thread.evidence,thread.status),(Role::Render,RoleEvidence::CapturedName,Evidence::UnwindPartial,Status::Partial));
        assert_eq!(thread.frames()[0].label(),"State::bind+0x4 (draw.rs:1772) in victory.exe");
        assert_eq!(thread.frames()[1].label(),"RtlUserThreadStart+0x2c in ntdll.dll");
        assert_eq!(thread.frames()[2].label(),"ntdll.dll+0x00000080 [NO SYMBOL]");
        assert_eq!(thread.frames()[2].kind(),stack_replay::FrameKind::NativeMissingSymbol);
    }
    #[test]fn schema3_missing_context_does_not_borrow_page_timestamp_or_role_evidence(){
        let d=json!({"schemaVersion":3,"captureTiming":{"captureStartedTimestampCounter":777},"threads":[{"threadId":11,"role":"input","roleEvidence":"not identified","capturedAtUtc":null,"coverage":{"status":"context-unavailable"},"frames":[]}]});
        let p=page(&config(),1,Phase::Onset,&d);let thread=&p.threads()[0];
        assert_eq!((thread.sample_qpc,thread.captured_at_utc.as_deref(),thread.evidence,thread.status,thread.role_evidence),(None,None,Evidence::Unavailable,Status::Missing,RoleEvidence::Unknown));
        assert!(thread.frames().is_empty());
    }
    #[test]fn package_summary_reads_human_schema3_counts_and_symbol_gaps(){
        let d=json!({"summary":{"threadCount":3,"partialThreadCount":2,"maxThreadPauseMilliseconds":0.125,"symbolizationStatus":"incomplete - unresolved frames remain"}});
        let text=package_summary(&config(),&d);
        assert!(text.contains("3 threads, 2 partial stacks; maximum thread pause 0.125 milliseconds"));
        assert!(text.contains("Native symbols: incomplete - unresolved frames remain"));
        assert!(!text.contains("null"));
        assert!(package_summary(&config(),&json!({})).contains("unavailable threads"));
    }
    #[test]fn failed_capture_document_uses_schema3_identity_without_fake_threads(){
        let d=failure_document(&config(),"helper deadline");
        assert_eq!(d["schemaVersion"],3);assert_eq!(d["process"]["processId"],1);assert_eq!(d["process"]["executableName"],"victory.exe");
        assert_eq!(d["summary"]["status"],"not-captured");assert_eq!(d["summary"]["symbolizationStatus"],"not captured");
        assert!(d["threads"].as_array().unwrap().is_empty());
        assert!(page(&config(),1,Phase::Onset,&d).threads().is_empty());
    }
}
