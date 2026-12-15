"""Run one locked development build or test in its owning Cargo workspace."""

import argparse
import hashlib
import os
import platform
import subprocess
import tarfile
import tempfile
import tomllib
import zipfile
from pathlib import Path

WINDOWS = Path(__file__).resolve().parents[2] / 'apps/windows'
WORKSPACES = {'tono-core': '.', 'tono-limiter': 'app', 'kode-bridge': 'vendor/kode-bridge'}
VERSION = '0.2.0'
REVISION = '02146cb950750e4c58e775708b0b5304ec02d020'
SIGNER = 'loadingalias ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBTKsMmaEC5lI60gBO1YhukiNOVX1DSBS3F6ryas5qhf'


def install():
    if platform.machine().lower() not in ('x86_64', 'amd64'):
        raise SystemExit('Use Cargo on this architecture')
    if platform.system() == 'Windows':
        archive = 'subrosa-x86_64-pc-windows-msvc.zip'
        binary = 'sr.exe'
        digest = '6283ae5ac8f844fac800c512f6e5b8efee1d465fa5cd6824758d325b5fd91848'
    elif platform.system() == 'Linux' and platform.libc_ver()[0] == 'glibc':
        archive = 'subrosa-x86_64-unknown-linux-gnu.tar.gz'
        binary = 'sr'
        digest = '78e471431cebca205e9859a060abb17d19b569cc66fd13cc0c373ac765d255de'
    else:
        raise SystemExit('Use Cargo on this platform')

    directory = Path.home() / '.cache' / 'tono' / VERSION / archive.split('.')[0]
    directory.mkdir(parents=True, exist_ok=True)
    exe = directory / binary
    if exe.exists() and hashlib.sha256(exe.read_bytes()).hexdigest() == digest:
        return exe
    with tempfile.TemporaryDirectory(dir=directory) as tmp:
        root = Path(tmp)
        signature = archive + '.sha256.sig'
        for name in (archive, signature):
            url = f'https://github.com/rebasedinc/subrosa/releases/download/subrosa-v{VERSION}/{name}'
            subprocess.run(['curl', '-q', '-fsSL', '--proto', '=https', '--max-time', '120',
                            '-o', root / name, url], check=True)
        checksum = hashlib.sha256((root / archive).read_bytes()).hexdigest()
        (root / 'signers').write_bytes((SIGNER + '\n').encode())
        subprocess.run(['ssh-keygen', '-Y', 'verify', '-f', root / 'signers', '-I', 'loadingalias',
                        '-n', 'loadingalias/subrosa:cargo-xtask-dist-build', '-s', root / signature],
                       input=f'{checksum}  {archive}\n'.encode(), check=True)
        member = archive.split('.')[0] + '/' + binary
        stage = root / binary
        if archive.endswith('.zip'):
            with zipfile.ZipFile(root / archive) as z:
                stage.write_bytes(z.read(member))
        else:
            with tarfile.open(root / archive) as t:
                stage.write_bytes(t.extractfile(member).read())
        if hashlib.sha256(stage.read_bytes()).hexdigest() != digest:
            raise SystemExit('Unexpected sr executable')
        stage.chmod(0o755)
        if subprocess.check_output([stage, '--version'], text=True).strip() != f'subrosa {VERSION} ({REVISION})':
            raise SystemExit('Unexpected sr version')
        stage.replace(exe)
    return exe


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument('command', choices=['build', 'test'])
    parser.add_argument('package', choices=WORKSPACES)
    tools = parser.add_mutually_exclusive_group()
    tools.add_argument('--cargo', action='store_true', help='use Cargo without checking or downloading sr')
    tools.add_argument('--sr', action='store_true', help='trial the signed CLI instead of Cargo')
    args = parser.parse_args()
    pin = tomllib.loads((WINDOWS / 'app/rust-toolchain.toml').read_text())['toolchain']['channel']
    explicit_target = 'CARGO_BUILD_TARGET' in os.environ
    if args.sr and explicit_target:
        parser.error('use Cargo for explicit targets')
    qualified = (args.package == 'tono-core' and pin == '1.99.0' and not explicit_target
                 and platform.system() == 'Linux' and platform.machine() == 'x86_64'
                 and platform.libc_ver()[0] == 'glibc')
    use_sr = args.sr or (qualified and not args.cargo)
    command = ['rustup', 'run', pin, install() if use_sr else 'cargo', args.command, '--locked', '-p', args.package]
    if use_sr and args.command == 'test':
        command.extend(['--verify-reuse', '--no-capture'])
    return subprocess.call(command, cwd=WINDOWS / WORKSPACES[args.package])


if __name__ == '__main__':
    raise SystemExit(main())
