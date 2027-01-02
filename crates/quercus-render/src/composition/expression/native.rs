//! ORC sees only generated straight-line numeric instructions. No user strings,
//! imports or project-supplied objects. The host supplies one fixed sampling ABI.
#[cfg(target_os = "linux")]
mod cache;
use super::Expr;
use libloading::Library;
use std::{
	collections::HashMap,
	ffi::{c_char, c_void},
	ptr::null_mut,
	sync::{Mutex, OnceLock},
};
type Ptr = *mut c_void;
type Read = unsafe extern "C" fn(Ptr, u32, f64) -> f64;
type Kernel = unsafe extern "C" fn(f64, f64, Ptr, Read) -> f64;
#[derive(Default)]
struct Inputs(Vec<(Expr, u64, Option<bool>)>);
fn ir(expr: &Expr, inputs: &mut Inputs) -> Option<String> {
	fn emit(
		e: &Expr,
		out: &mut String,
		n: &mut u32,
		inputs: &mut Inputs,
		seed: u64,
		fixed: Option<bool>,
	) -> Option<String> {
		*n += 1;
		if *n > 96 {
			return None;
		}
		match e {
			Expr::Value => Some("%value".into()),
			Expr::Time => Some("%time".into()),
			Expr::Constant(v) if v.is_finite() => Some(format!("0x{:016X}", v.to_bits())),
			Expr::Add(pair) | Expr::Mul(pair) | Expr::Div(pair) => {
				let id = *n;
				let a = emit(&pair[0], out, n, inputs, seed, fixed)?;
				let b = emit(&pair[1], out, n, inputs, seed, fixed)?;
				if matches!(e, Expr::Div(_)) {
					// The interpreter rejects nonfinite quotients even when used as a
					// denominator. Propagate NaN so the root falls back to exact error handling.
					out.push_str(&format!("  %q{id} = fdiv double {a}, {b}\n  %check{id} = fsub double %q{id}, %q{id}\n  %ok{id} = fcmp ord double %check{id}, 0.0\n  %v{id} = select i1 %ok{id}, double %q{id}, double 0x7FF8000000000000\n"));
				} else {
					let op = if matches!(e, Expr::Add(_)) {
						"fadd"
					} else {
						"fmul"
					};
					out.push_str(&format!("  %v{id} = {op} double {a}, {b}\n"));
				}
				Some(format!("%v{id}"))
			}
			Expr::Seeded(v, t, inner) => emit(
				inner,
				out,
				n,
				inputs,
				seed.wrapping_add(v.to_bits().rotate_left(17)),
				Some(*t),
			),
			Expr::Constant(_) => None,
			_ => {
				let id = *n;
				let (op, arg) = match e {
					Expr::Sin(inner) | Expr::Cos(inner) | Expr::ValueAtTime(inner) => {
						let v = emit(inner, out, n, inputs, seed, fixed)?;
						let placeholder = Box::new(Expr::Time);
						let node = match e {
							Expr::Sin(_) => Expr::Sin(placeholder),
							Expr::Cos(_) => Expr::Cos(placeholder),
							_ => Expr::ValueAtTime(placeholder),
						};
						(node, v)
					}
					_ => (e.clone(), "0.0".to_owned()),
				};
				let slot = inputs.0.len();
				inputs.0.push((op, seed, fixed));
				out.push_str(&format!(
					"  %v{id} = call double %read(ptr %ctx, i32 {slot}, double {arg})\n"
				));
				Some(format!("%v{id}"))
			}
		}
	}
	let mut out =
		String::from("define double @sample(double %time, double %value, ptr %ctx, ptr %read) {\n");
	let v = emit(expr, &mut out, &mut 0, inputs, 0, None)?;
	out.push_str(&format!("  ret double {v}\n}}\n"));
	Some(out)
}

// Each entry owns the executable memory that backs its function pointer.
struct Code {
	#[cfg(target_os = "linux")]
	_cache: Option<Box<cache::Cache>>,
	jit: Ptr,
	call: Kernel,
	dispose: unsafe extern "C" fn(Ptr) -> Ptr,
	consume: unsafe extern "C" fn(Ptr),
}
// SAFETY: materialization is complete before publication. Calls are pure and
// the cache lock excludes teardown. The LLVM library lives for the process.
unsafe impl Send for Code {}
// The JIT is never mutated after publication and the function is reentrant.
unsafe impl Sync for Code {}
impl Drop for Code {
	fn drop(&mut self) {
		unsafe {
			let err = (self.dispose)(self.jit);
			if !err.is_null() {
				(self.consume)(err);
			}
		}
	}
}
// The process may exit with compilation still in flight after the last player
// was dropped. Drain the active job (including an unpublished Code's Drop)
// before LLVM's global destructors run. Never wait under the Windows loader lock.
#[cfg(unix)]
static STOPPED: Mutex<bool> = Mutex::new(false);
#[cfg(unix)]
extern "C" fn stop_compilation() {
	*STOPPED.lock().unwrap_or_else(|e| e.into_inner()) = true;
}

fn compile(body: &str) -> Option<Code> {
	static LLVM: OnceLock<Option<Library>> = OnceLock::new();
	// SAFETY: fixed system library paths, LLVM 23 C signatures. Resolve every
	// dependency before allocating anything. ORC takes ownership of added modules.
	unsafe {
		let lib = LLVM
			.get_or_init(|| {
				#[cfg(target_os = "linux")]
				let l = {
					let bundled = std::env::current_exe().ok()?.parent()?.join("libLLVM-23.so");
					if bundled.is_file() {
						Library::new(bundled).ok()?
					} else {
						Library::new("/usr/lib/libLLVM-23.so").ok()?
					}
				};
				#[cfg(target_os = "macos")]
				let l = Library::new(
					std::env::current_exe()
						.ok()?
						.parent()?
						.join("../Frameworks/libLLVM-23.dylib"),
				)
				.or_else(|_| {
					Library::new(if cfg!(target_arch = "aarch64") {
						"/opt/homebrew/opt/llvm@23/lib/libLLVM.dylib"
					} else {
						"/usr/local/opt/llvm@23/lib/libLLVM.dylib"
					})
				})
				.ok()?;
				#[cfg(windows)]
				let l = Library::new(std::env::current_exe().ok()?.parent()?.join("LLVM-C.dll"))
					.ok()?;
				for suffix in ["TargetInfo", "Target", "TargetMC", "AsmPrinter"] {
					let name = format!(
						"LLVMInitialize{}{suffix}",
						if cfg!(target_arch = "aarch64") {
							"AArch64"
						} else {
							"X86"
						}
					);
					(l.get::<unsafe extern "C" fn()>(name.as_bytes()).ok()?)();
				}
				// Register after dlopen so this handler runs first (LIFO).
				#[cfg(unix)]
				if libc::atexit(stop_compilation) != 0 {
					return None;
				}
				Some(l)
			})
			.as_ref()?;
		macro_rules! api {($name:ident,($($t:ty),*) -> $ret:ty)=>{*lib.get::<unsafe extern "C" fn($($t),*)->$ret>(stringify!($name).as_bytes()).ok()?}}
		let create = api!(LLVMOrcCreateLLJIT,(*mut Ptr,Ptr)->Ptr);
		let dispose = api!(LLVMOrcDisposeLLJIT,(Ptr)->Ptr);
		let consume = api!(LLVMConsumeError,(Ptr)->());
		let context = api!(LLVMContextCreate,()->Ptr);
		let get = api!(LLVMOrcCreateNewThreadSafeContextFromLLVMContext,(Ptr)->Ptr);
		let release = api!(LLVMOrcDisposeThreadSafeContext,(Ptr)->());
		let buffer = api!(LLVMCreateMemoryBufferWithMemoryRangeCopy,(*const c_char,usize,*const c_char)->Ptr);
		let parse = api!(LLVMParseIRInContext,(Ptr,Ptr,*mut Ptr,*mut *mut c_char)->i32);
		let module = api!(LLVMOrcCreateNewThreadSafeModule,(Ptr,Ptr)->Ptr);
		let dylib = api!(LLVMOrcLLJITGetMainJITDylib,(Ptr)->Ptr);
		let add = api!(LLVMOrcLLJITAddLLVMIRModule,(Ptr,Ptr,Ptr)->Ptr);
		let lookup = api!(LLVMOrcLLJITLookup,(Ptr,*mut u64,*const c_char)->Ptr);
		#[cfg(target_os = "linux")]
		let (cache, layer, transform, load) = {
			let feature_string = api!(LLVMGetHostCPUFeatures,()->*mut c_char);
			let dispose_string = api!(LLVMDisposeMessage,(*mut c_char)->());
			let start = api!(LLVMGetBufferStart,(Ptr)->*const c_char);
			let size = api!(LLVMGetBufferSize,(Ptr)->usize);
			let layer = api!(LLVMOrcLLJITGetObjTransformLayer,(Ptr)->Ptr);
			type Callback = unsafe extern "C" fn(Ptr, *mut Ptr) -> Ptr;
			let transform = api!(LLVMOrcObjectTransformLayerSetTransform,(Ptr,Callback,Ptr)->());
			let load = api!(LLVMOrcLLJITAddObjectFile,(Ptr,Ptr,Ptr)->Ptr);
			let features = feature_string();
			let cache = if features.is_null() {
				None
			} else {
				let c = cache::Cache::new(
					body,
					std::ffi::CStr::from_ptr(features).to_bytes(),
					start,
					size,
				);
				dispose_string(features);
				c
			};
			(cache, layer, transform, load)
		};
		let check = |e: Ptr| {
			if e.is_null() {
				Some(())
			} else {
				consume(e);
				None
			}
		};
		let mut jit = null_mut();
		check(create(&mut jit, null_mut()))?;
		let mut code = Code {
			#[cfg(target_os = "linux")]
			_cache: cache,
			jit,
			call: identity,
			dispose,
			consume,
		};
		#[cfg(not(target_os = "linux"))]
		let loaded = false;
		#[cfg(target_os = "linux")]
		let loaded = if let Some(bytes) = code._cache.as_deref().and_then(cache::Cache::read) {
			let obj = buffer(bytes.as_ptr().cast(), bytes.len(), c"oak".as_ptr());
			check(load(jit, dylib(jit), obj))?;
			if std::env::var_os("OAK_DEBUG_HW").is_some() {
				eprintln!("[expressions] loaded ORC object");
			}
			true
		} else {
			if let Some(c) = code._cache.as_deref_mut() {
				transform(layer(jit), cache::capture, std::ptr::from_mut(c).cast());
			}
			false
		};
		if !loaded {
			let raw = context();
			let ts = get(raw);
			let mut m = null_mut();
			let mem = buffer(body.as_ptr().cast(), body.len(), c"oak".as_ptr());
			if parse(raw, mem, &mut m, null_mut()) != 0 {
				release(ts);
				return None;
			}
			let shared = module(m, ts);
			release(ts);
			check(add(jit, dylib(jit), shared))?;
		}
		let mut addr = 0;
		check(lookup(jit, &mut addr, c"sample".as_ptr()))?;
		if addr == 0 {
			return None;
		}
		code.call = std::mem::transmute::<usize, Kernel>(addr as usize);
		Some(code)
	}
}
extern "C" fn identity(_: f64, v: f64, _: Ptr, _: Read) -> f64 {
	v
}
use std::sync::{Arc, Weak};
type Slot = OnceLock<Option<Code>>;
type Cache = HashMap<String, Weak<Slot>>;
pub(super) struct Prepared(Arc<Slot>, Inputs);
impl Prepared {
	pub fn new(expr: &Expr) -> Option<Self> {
		let mut inputs = Inputs::default();
		let key = ir(expr, &mut inputs)?;
		static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
		let mut entries = CACHE.get_or_init(Default::default).lock().ok()?;
		if let Some(slot) = entries.get(&key).and_then(Weak::upgrade) {
			return Some(Self(slot, inputs));
		}
		entries.retain(|_, slot| slot.strong_count() > 0);
		if entries.len() >= 64 {
			return None;
		}
		type Job = (String, Weak<Slot>);
		static WORKER: OnceLock<Option<std::sync::mpsc::SyncSender<Job>>> = OnceLock::new();
		let worker = WORKER
			.get_or_init(|| {
				let (tx, rx) = std::sync::mpsc::sync_channel::<Job>(64);
				std::thread::Builder::new()
					.name("quercus-orc".into())
					.spawn(move || {
						for (key, slot) in rx {
							#[cfg(unix)]
							let running = STOPPED.lock().unwrap_or_else(|e| e.into_inner());
							#[cfg(unix)]
							if *running {
								break;
							}
							if let Some(slot) = slot.upgrade() {
								let _ = slot.set(compile(&key));
							}
						}
					})
					.ok()?;
				Some(tx)
			})
			.as_ref()?;
		let slot = Arc::new(Slot::new());
		worker.try_send((key.clone(), Arc::downgrade(&slot))).ok()?;
		entries.insert(key, Arc::downgrade(&slot));
		Some(Self(slot, inputs))
	}
	pub fn sample<F: Fn(&Expr, u64, Option<bool>, f64) -> Option<f64>>(
		&self,
		time: f64,
		value: f64,
		lookup: F,
	) -> Option<f64> {
		struct Context<'a, F>(&'a Inputs, F);
		unsafe extern "C" fn read<F: Fn(&Expr, u64, Option<bool>, f64) -> Option<f64>>(
			ptr: Ptr,
			index: u32,
			arg: f64,
		) -> f64 {
			// SAFETY: sample passes this stack frame synchronously. Never unwind through machine code.
			let context = unsafe { &*ptr.cast::<Context<F>>() };
			std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
				let (node, seed, fixed) = context.0 .0.get(index as usize)?;
				match node {
					Expr::Sin(_) => Some(arg.sin()),
					Expr::Cos(_) => Some(arg.cos()),
					_ => (context.1)(node, *seed, *fixed, arg),
				}
			}))
			.ok()
			.flatten()
			.unwrap_or(f64::NAN)
		}
		let code = self.0.get()?.as_ref()?;
		let mut ctx = Context(&self.1, lookup);
		let v = unsafe { (code.call)(time, value, std::ptr::from_mut(&mut ctx).cast(), read::<F>) };
		v.is_finite().then_some(v)
	}
}
#[test]
fn scalar_native() {
	let expr = Expr::Add(Box::new([
		Expr::Value,
		Expr::Mul(Box::new([Expr::Time, Expr::Constant(-2.5)])),
	]));
	let Some(code) = compile(&ir(&expr, &mut Inputs::default()).unwrap()) else {
		assert!(std::env::var_os("QUERCUS_REQUIRE_LLVM").is_none());
		return;
	};
	unsafe extern "C" fn unused(_: Ptr, _: u32, _: f64) -> f64 {
		f64::NAN
	}
	for i in -120..120 {
		let t = i as f64 / 30.;
		assert_eq!(
			unsafe { (code.call)(t, 11., null_mut(), unused) },
			11. + t * (-2.5)
		);
	}
	assert!(ir(&Expr::Wiggle(1., 2.), &mut Inputs::default()).is_some());
}

#[test]
fn prepared_division() {
	let e = Expr::Div(Box::new([
		Expr::Value,
		Expr::Div(Box::new([Expr::Value, Expr::Time])),
	]));
	let a = Prepared::new(&e).unwrap();
	let b = Prepared::new(&e).unwrap();
	assert!(Arc::ptr_eq(&a.0, &b.0));
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
	while a.0.get().is_none() && std::time::Instant::now() < deadline {
		std::thread::sleep(std::time::Duration::from_millis(5));
	}
	if a.0.get().is_some_and(Option::is_some) || std::env::var_os("QUERCUS_REQUIRE_LLVM").is_some()
	{
		assert_eq!(a.sample(2., 4., |_, _, _, _| None), Some(2.));
		assert_eq!(b.sample(0., 4., |_, _, _, _| None), None);
	}
}

#[test]
fn shared_machine_code_keeps_sampler_state_local() {
	let prepare = |seed, amp| {
		let e = Expr::Seeded(
			seed,
			true,
			Box::new(Expr::Add(Box::new([
				Expr::Wiggle(3., amp),
				Expr::Sin(Box::new(Expr::ValueAtTime(Box::new(Expr::Time)))),
			]))),
		);
		Prepared::new(&e).unwrap()
	};
	let a = prepare(1., 10.);
	let b = prepare(2., 25.);
	assert!(Arc::ptr_eq(&a.0, &b.0));
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
	while a.0.get().is_none() && std::time::Instant::now() < deadline {
		std::thread::sleep(std::time::Duration::from_millis(5));
	}
	if a.0.get().is_none_or(Option::is_none) {
		assert!(std::env::var_os("QUERCUS_REQUIRE_LLVM").is_none());
		return;
	}
	for (k, seed, amp) in [(&a, 1f64, 10.), (&b, 2f64, 25.)] {
		let out = k.sample(0.25, 0., |e, delta, fixed, t| {
			if delta != seed.to_bits().rotate_left(17) || fixed != Some(true) {
				return None;
			}
			match e {
				Expr::Wiggle(_, a) => Some(*a),
				Expr::ValueAtTime(_) => Some(t),
				_ => None,
			}
		});
		assert_eq!(out, Some(amp + 0.25f64.sin()));
	}
}
