import sys, time, subprocess, tempfile, re
from pathlib import Path
from subrosa import install

sr = install()
pkg = sys.argv[1]
workspace, crate = {'tono-core':('.', 'crates/tono-core'), 'tono-limiter':('app','crates/tono-limiter'), 'kode-bridge':('vendor/kode-bridge','.') }[pkg]
other = Path(tempfile.mkdtemp()) / 'b'
subprocess.run(['git','worktree','add','--detach',other,'HEAD'],check=True)
a = Path('apps/windows') / workspace
b = other / a
subprocess.run(['cargo','fetch','--locked'],cwd=a,check=True,stdout=subprocess.DEVNULL)
def run(path, phase, tool, cmd='build'):
    args = [tool, cmd,'--locked','-p',pkg]
    if cmd == 'test':
        args += ['--verify-reuse','--no-capture'] if tool == sr else ['--','--nocapture']
    t = time.monotonic()
    p = subprocess.run(args,cwd=path,stdout=subprocess.PIPE,stderr=subprocess.STDOUT)
    out = p.stdout.decode(errors='replace')
    print('MEASURE',pkg,phase,Path(tool).name,round(time.monotonic()-t,3),p.returncode)
    print(out[-2000:] if p.returncode else out[-350:])
    if cmd=='test':
        names=sorted(re.findall(r'test ([^\r\n]+?) \.\.\. ok',out))
        print('CASES',len(names),names[:3])
        return names if not p.returncode else []
for phase,path in [('cold',a),('warm',a),('edit',a),('second',b),('test',a),('repeat',a)]:
    if phase=='edit':
        with (a/crate/'src/lib.rs').open('a') as f:
            f.write('\n/// Build probe.\npub fn sr_probe() -> u32 { 42 }\n#[test] fn sr_probe_test() { assert_eq!(sr_probe(),42); }\n')
    x,y=[run(path,phase,tool,'test' if phase in ('test','repeat') else 'build') for tool in ('cargo',sr)]
    if x is not None: print('PARITY',bool(x) and x==y,'probe', 'sr_probe_test' in y)
