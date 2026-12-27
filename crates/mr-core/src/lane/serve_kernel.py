import glob, json, os, pathlib, re, subprocess, sys, time, urllib.request

MODEL_URL = os.environ["MR_MODEL_URL"]
DRAFT_URL = os.environ.get("MR_DRAFT_URL", "")
SERVE_DIR = pathlib.Path(os.environ.get("MR_SERVE_DIR", "/kaggle/working/serve"))
CTX = os.environ.get("MR_CTX", "8192")
# Which cards to expose. Unset means *every* card the machine has: Kaggle's NvidiaTeslaT4 is two
# 16 GB cards, and pinning to one silently halves the memory a job can use. A 14 GB model then
# cannot fit however small the context is, and llama.cpp reports it as a plain CUDA OOM - so the
# failure looked like an oversized model rather than the one-card limit this line imposed.
# MR_GPUS is set only when the job asked for a specific card.
GPUS = os.environ.get("MR_GPUS", "")
SPEC = os.environ.get("MR_SPEC", "draft-mtp")
NDRAFT = os.environ.get("MR_NDRAFT", "3")
LLAMA_TAG = os.environ.get("MR_LLAMA_TAG", "b13665")
PORT = int(os.environ.get("MR_PORT", "8000"))
# How long the session may sit with no request before it shuts itself down. Kaggle bills the
# session, not the request, so a server nobody is calling is pure waste; 0 disables the rule.
IDLE_SECS = int(os.environ.get("MR_IDLE_SECS", "300"))
# Request slots, or 0 for "let llama.cpp decide". 0 is the default because --fit measures the
# device and beats any arithmetic done here; a set value means the caller wants that exact number.
PARALLEL = int(os.environ.get("MR_PARALLEL", "0"))
# The server-wide KV pool, i.e. slots * per-slot context. Only set when PARALLEL is.
CTX_TOTAL = int(os.environ.get("MR_CTX_TOTAL", "0"))
# KV cache type for the slots; empty leaves llama.cpp's f16 default alone.
KV_TYPE = os.environ.get("MR_KV_TYPE", "")
# Source build override: a model architecture that upstream llama.cpp has not released yet is
# served from a fork. Empty means the pinned release download.
LLAMA_REPO = os.environ.get("MR_LLAMA_REPO", "")
LLAMA_REF = os.environ.get("MR_LLAMA_REF", "")
ASSETS = [
    f"https://github.com/ggml-org/llama.cpp/releases/download/{LLAMA_TAG}/llama-{LLAMA_TAG}-bin-ubuntu-cuda-12.8-x64.tar.gz",
    f"https://github.com/ggml-org/llama.cpp/releases/download/{LLAMA_TAG}/cudart-llama-{LLAMA_TAG}-bin-ubuntu-cuda-12.8-x64.tar.gz",
]
CLOUDFLARED = "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-amd64"


def say(msg):
    print("[serve] " + str(msg), flush=True)


def download(url, dest):
    dest = pathlib.Path(dest)
    if dest.exists() and dest.stat().st_size > 0:
        say("cached " + dest.name)
        return dest
    dest.parent.mkdir(parents=True, exist_ok=True)
    say("downloading " + url)
    subprocess.run(["curl", "-L", "--fail", "--retry", "5", "--retry-delay", "5",
                    "-C", "-", "-o", str(dest), url], check=True)
    say("got " + dest.name)
    return dest


SERVE_DIR.mkdir(parents=True, exist_ok=True)
if LLAMA_REPO:
    # Build a fork that carries the model architecture this release does not have. Pinned to the
    # exact ref the job names, so two identical jobs compile the same tree.
    say("building llama.cpp from " + LLAMA_REPO + " ref " + LLAMA_REF)
    src_dir = SERVE_DIR / "llama-src"
    build_dir = src_dir / "build"
    if not (build_dir / "bin" / "llama-server").exists():
        if src_dir.exists():
            subprocess.run(["rm", "-rf", str(src_dir)], check=True)
        subprocess.run(["git", "clone", "--filter=blob:none",
                        "https://github.com/" + LLAMA_REPO + ".git", str(src_dir)], check=True)
        subprocess.run(["git", "-C", str(src_dir), "fetch", "origin", LLAMA_REF], check=True)
        subprocess.run(["git", "-C", str(src_dir), "checkout", "--detach", "FETCH_HEAD"], check=True)
        if subprocess.run(["which", "cmake"], capture_output=True).returncode != 0:
            subprocess.run([sys.executable, "-m", "pip", "install", "--quiet", "cmake"], check=True)
        # Kaggle's serving lane schedules NVIDIA_TESLA_T4 (sm_75); building just that arch keeps
        # the compile short instead of producing code for every GPU generation.
        configure = ["cmake", "-S", str(src_dir), "-B", str(build_dir),
                     "-DCMAKE_BUILD_TYPE=Release", "-DGGML_CUDA=ON",
                     "-DCMAKE_CUDA_ARCHITECTURES=75", "-DGGML_NATIVE=OFF",
                     "-DGGML_CUDA_NO_VMM=ON",
                     "-DLLAMA_BUILD_TESTS=OFF", "-DLLAMA_BUILD_EXAMPLES=OFF",
                     "-DLLAMA_CURL=OFF"]
        subprocess.run(configure, check=True)
        subprocess.run(["cmake", "--build", str(build_dir), "--target", "llama-server",
                        "-j", str(os.cpu_count() or 4)], check=True)
    say("source build finished under " + str(build_dir))
else:
    for url in ASSETS:
        tar = download(url, SERVE_DIR / url.rsplit("/", 1)[-1])
        subprocess.run(["tar", "-xzf", str(tar), "-C", str(SERVE_DIR)], check=True)

found = glob.glob(str(SERVE_DIR / "**" / "llama-server"), recursive=True)
if not found:
    print("[serve] FATAL llama-server not found under " + str(SERVE_DIR), flush=True)
    sys.exit(1)
server_bin = found[0]
bin_dir = str(pathlib.Path(server_bin).parent)
say("llama-server at " + server_bin)

cf = SERVE_DIR / "cloudflared"
if not cf.exists():
    download(CLOUDFLARED, cf)
cf.chmod(0o755)

model_path = download(MODEL_URL, SERVE_DIR / MODEL_URL.rsplit("/", 1)[-1])
say("model bytes " + str(model_path.stat().st_size))
draft_path = None
if DRAFT_URL:
    draft_path = download(DRAFT_URL, SERVE_DIR / "draft" / DRAFT_URL.rsplit("/", 1)[-1])
    say("draft bytes " + str(draft_path.stat().st_size))

env = dict(os.environ)
libs = {bin_dir} | {str(p) for p in SERVE_DIR.rglob("*.so*")}
libs |= {str(p.parent) for p in SERVE_DIR.rglob("libcudart.so*")}
if LLAMA_REPO:
    # Source builds link the installed toolkit, not the prebuilt release's CUDA runtime.
    libs |= {"/usr/local/cuda/lib64", "/usr/local/cuda/targets/x86_64-linux/lib"}
env["LD_LIBRARY_PATH"] = ":".join(sorted(libs)) + ":" + env.get("LD_LIBRARY_PATH", "")
# T4 cannot use programmatic dependent launch. Avoid probing newer PTX on older drivers.
env.setdefault("GGML_CUDA_PDL", "0")
if GPUS:
    env["CUDA_VISIBLE_DEVICES"] = GPUS

# The pool is sized before it is shared out. When PARALLEL is unset, llama.cpp sizes everything
# itself: --fit off means "do not shrink what I was told", and what we told it was one context.
ctx_flags = ["--ctx-size", str(CTX_TOTAL or CTX)]
if PARALLEL > 0:
    # -np N slots over a pool of N * ctx, with --kv-unified-per-slot stating the per-slot
    # ceiling explicitly. Measured on b12969: -c 32768 -np 4 without the flag reports
    # n_ctx_slot = 8192, so the pool is divided rather than allocated per slot. Passing both
    # sizes the pool for the slots and states each slot's limit instead of inferring it.
    ctx_flags += ["--parallel", str(PARALLEL), "--kv-unified-per-slot", str(CTX)]
if KV_TYPE:
    ctx_flags += ["--cache-type-k", KV_TYPE, "--cache-type-v", KV_TYPE]

argv = [server_bin, "-m", str(model_path), "--host", "127.0.0.1", "--port", str(PORT),
        "--n-gpu-layers", "99", "--fit", "off"] + ctx_flags + [
        "--flash-attn", "on", "--jinja", "--metrics"]
if draft_path is not None:
    argv += ["--model-draft", str(draft_path)]
if SPEC and SPEC != "none":
    argv += ["--spec-type", SPEC, "--spec-draft-n-max", str(NDRAFT)]
    # These sampler values are load-bearing for MTP, not stylistic. With greedy/low-temperature
    # sampling the draft head and the trunk agree too easily and the pair degenerates into loops;
    # the published recipe is temp 1.0, top-k 20, top-p 0.95, min-p 0.0, presence-penalty 1.5.
    argv += ["--temp", "1.0", "--top-k", "20", "--top-p", "0.95",
             "--min-p", "0.0", "--presence-penalty", "1.5"]
for extra in filter(None, os.environ.get("MR_EXTRA_ARGS", "").split("\x1f")):
    argv.append(extra)
say("CUDA_VISIBLE_DEVICES=" + str(env.get("CUDA_VISIBLE_DEVICES", "(all)")) + " ctx=" + str(CTX) + " spec=" + SPEC)
say("argv: " + " ".join(argv))

log_path = SERVE_DIR / "llama.log"
llama_log = open(log_path, "w")
srv = subprocess.Popen(argv, stdout=llama_log, stderr=subprocess.STDOUT, env=env)
say("llama-server pid " + str(srv.pid))

healthy = False
for _ in range(420):
    if srv.poll() is not None:
        print("[serve] FATAL llama-server exited rc=" + str(srv.returncode) + "\n"
              + log_path.read_text(errors="replace")[-6000:], flush=True)
        sys.exit(1)
    try:
        with urllib.request.urlopen("http://127.0.0.1:" + str(PORT) + "/health", timeout=3) as r:
            if r.status == 200:
                healthy = True
                break
    except Exception:
        pass
    time.sleep(2)
if not healthy:
    print("[serve] FATAL /health never ready\n"
          + log_path.read_text(errors="replace")[-6000:], flush=True)
    sys.exit(1)
say("llama-server healthy")
for line in log_path.read_text(errors="replace").splitlines():
    if "offloaded" in line or "spec" in line.lower():
        say("LOG " + line.strip())

# The tunnel is the only part of this that depends on somebody else's capacity, and a quick
# tunnel is refused outright when Cloudflare is rate-limiting (a shared cloud IP gets 429 with
# "Tunnelstore request failed"). That is a retryable condition, not a broken run: llama-server is
# already healthy and holding ~12 GB of weights, so throwing the session away over it wastes the
# whole download. Retry with backoff for several minutes before giving up.
cf_log_path = SERVE_DIR / "cloudflared.log"
tun = None
url = None


def start_tunnel():
    handle = open(cf_log_path, "a")
    proc = subprocess.Popen([str(cf), "tunnel", "--url", "http://127.0.0.1:" + str(PORT),
                             "--no-autoupdate"], stdout=handle, stderr=subprocess.STDOUT)
    return proc, handle


for attempt in range(12):
    tun, cf_handle = start_tunnel()
    say("cloudflared attempt " + str(attempt + 1))
    for _ in range(60):
        text = cf_log_path.read_text(errors="replace")
        m = re.findall(r"https://[a-z0-9-]+\.trycloudflare\.com", text)
        if m:
            url = m[-1]
            break
        if tun.poll() is not None:
            break
        time.sleep(2)
    if url:
        break
    text = cf_log_path.read_text(errors="replace")
    if "429" in text or "rate" in text.lower():
        say("cloudflared rate-limited; backing off before retrying")
    elif "code: 1003" in text or "unauthorized" in text.lower():
        print("[serve] FATAL cloudflared refused the quick tunnel; it needs an account here\n"
              + text[-2000:], flush=True)
        sys.exit(1)
    else:
        say("no tunnel URL yet; last lines: " + text[-300:].replace(chr(10), " "))
    if tun.poll() is None:
        tun.terminate()
        try:
            tun.wait(timeout=10)
        except Exception:
            tun.kill()
    time.sleep(min(60, 10 * (attempt + 1)))

if not url:
    print("[serve] FATAL no tunnel URL after retries; llama-server is healthy on 127.0.0.1:"
          + str(PORT) + " but nothing can reach it\n"
          + cf_log_path.read_text(errors="replace")[-3000:], flush=True)
    sys.exit(1)

endpoint = {"base_url": url + "/v1", "endpoint": url, "health": url + "/health",
            "model": model_path.name, "spec": SPEC, "ctx": int(CTX), "idle_secs": IDLE_SECS}
(pathlib.Path("/kaggle/working") / "endpoint.json").write_text(json.dumps(endpoint, indent=1))
say("ENDPOINT " + json.dumps(endpoint))


def activity():
    """(tokens moved, requests in flight) - or None when the metrics cannot be read.

    Both halves matter, and reading only one of them is a bug with a long fuse. Generated tokens
    alone go flat for the entire prefill of a long prompt, so a 128k request looks exactly like an
    idle server for minutes and the watchdog below shuts the session down mid-request. Prompt
    tokens count that work; requests_processing covers the gap before the first prompt token is
    even counted. Either moving means the session is doing what it was rented for.

    /health is useless here by design: it answers "the model is loaded" whether or not anyone has
    ever called, and llama.cpp documents that scraping an endpoint does not count as activity - so
    our own polling cannot keep the session alive, which is exactly what we want.
    """
    try:
        with urllib.request.urlopen("http://127.0.0.1:" + str(PORT) + "/metrics", timeout=5) as r:
            text = r.read().decode(errors="replace")
    except Exception:
        return None
    tokens = 0
    in_flight = 0
    seen = False
    for line in text.splitlines():
        for name, target in (("llamacpp:tokens_predicted_total ", "predicted"),
                             ("llamacpp:prompt_tokens_total ", "prompt")):
            if line.startswith(name):
                try:
                    tokens += int(float(line.split(" ", 1)[1]))
                    seen = True
                except ValueError:
                    pass
        if line.startswith("llamacpp:requests_processing "):
            try:
                in_flight = max(in_flight, int(float(line.split(" ", 1)[1])))
                seen = True
            except ValueError:
                pass
    return (tokens, in_flight) if seen else None


last_work = activity()
last_seen = time.time()
if IDLE_SECS > 0:
    say("idle shutdown after " + str(IDLE_SECS) + "s with no request"
        + ("" if last_work is not None else " (metrics unreadable; falling back to wall clock)"))

while True:
    time.sleep(30)
    for proc, name in ((srv, "llama-server"), (tun, "cloudflared")):
        if proc.poll() is not None:
            tail = ""
            if name == "llama-server":
                tail = "\n" + log_path.read_text(errors="replace")[-4000:]
            print("[serve] FATAL " + name + " died while holding the session (rc="
                  + str(proc.returncode) + ")" + tail, flush=True)
            sys.exit(1)
    if IDLE_SECS <= 0:
        continue
    now = activity()
    if now is None:
        # The endpoint is enabled by us, so this means the server is wedged rather than merely
        # quiet. Hold the session: shutting down on a failed read would kill a busy server.
        continue
    busy = now[1] > 0
    if busy or last_work is None or now != last_work:
        last_work = now
        last_seen = time.time()
        continue
    idle = time.time() - last_seen
    if idle >= IDLE_SECS:
        say("no request for " + str(int(idle)) + "s (counters still " + str(now)
            + "); shutting the session down so it stops billing")
        try:
            tun.terminate()
        except Exception:
            pass
        srv.terminate()
        try:
            srv.wait(timeout=30)
        except Exception:
            srv.kill()
        sys.exit(0)
