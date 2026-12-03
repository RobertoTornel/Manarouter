import glob, json, os, pathlib, re, subprocess, sys, time, urllib.request

MODEL_URL = os.environ["MR_MODEL_URL"]
DRAFT_URL = os.environ.get("MR_DRAFT_URL", "")
SERVE_DIR = pathlib.Path(os.environ.get("MR_SERVE_DIR", "/kaggle/working/serve"))
CTX = os.environ.get("MR_CTX", "8192")
GPUS = os.environ.get("MR_GPUS", "0")
SPEC = os.environ.get("MR_SPEC", "draft-mtp")
NDRAFT = os.environ.get("MR_NDRAFT", "3")
LLAMA_TAG = os.environ.get("MR_LLAMA_TAG", "b12948")
PORT = int(os.environ.get("MR_PORT", "8000"))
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
env["LD_LIBRARY_PATH"] = ":".join(sorted(libs)) + ":" + env.get("LD_LIBRARY_PATH", "")
if GPUS:
    env["CUDA_VISIBLE_DEVICES"] = GPUS

argv = [server_bin, "-m", str(model_path), "--host", "127.0.0.1", "--port", str(PORT),
        "--n-gpu-layers", "99", "--fit", "off", "--ctx-size", str(CTX),
        "--flash-attn", "on", "--jinja"]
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
            "model": model_path.name, "spec": SPEC, "ctx": CTX}
(pathlib.Path("/kaggle/working") / "endpoint.json").write_text(json.dumps(endpoint, indent=1))
say("ENDPOINT " + json.dumps(endpoint))

while True:
    time.sleep(60)
    for proc, name in ((srv, "llama-server"), (tun, "cloudflared")):
        if proc.poll() is not None:
            print("[serve] FATAL " + name + " died while holding the session", flush=True)
            sys.exit(1)
