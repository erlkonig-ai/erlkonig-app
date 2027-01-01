#!/usr/bin/env python3
"""Fail closed on unresolved checked-in release inputs, before build or signing."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib

import soma_input


SIBLING_NAMES = frozenset({
    'faculties', 'triblespace-rs', 'anybytes', 'jerky', 'mary',
    'GORBIE', 'cubecl-fork', 'burn-fork', 'cubek-fork', 'soma', 'songbird',
})


def validate_sources(inputs, *, embedded_mini=False):
    names = set()
    for item in inputs['siblings']:
        if not re.fullmatch('[A-Za-z0-9_-]+', item['path']) or item['path'] in names:
            raise ValueError('invalid or duplicate sibling path')
        names.add(item['path'])
        for overlay in overlays(item):
            if (not re.fullmatch(r'ci/overlays/[a-z0-9-]+\.patch', overlay['path'])
                    or not re.fullmatch('[0-9a-f]{64}', overlay['sha256'])
                    or not re.fullmatch('[0-9a-f]{40}', overlay['tree'])):
                raise ValueError('invalid source overlay: ' + item['path'])
        if item['path'] == 'soma' and 'crate' in item:
            soma_input.validate_pin(item)
            continue
        access = item.get('access', 'public')
        verified = item['public_ref_verified']
        if (access not in ('public', 'restricted') or type(verified) is not bool
                or (access == 'restricted' and verified)
                or not re.fullmatch(r'https://github.com/[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:\.git)?', item['url'] or '')
                or not re.fullmatch('[0-9a-f]{40}', item['commit'])
                or not re.fullmatch('[0-9a-f]{40}', item['tree'])):
            raise ValueError('invalid Git source pin: ' + item['path'])
        if not embedded_mini and (access != 'public' or not verified):
            raise ValueError('unresolved public sibling: ' + item['path'])
    for item in inputs['git_patches']:
        if item['public_ref_verified'] is not True:
            raise ValueError('unresolved Git dependency: ' + item['package'])
    if names != (SIBLING_NAMES | {'drive'} if embedded_mini else SIBLING_NAMES):
        raise ValueError('unexpected source closure')


def lock_git_sources(lock_text):
    """Every Git source a Cargo.lock resolves, as (repository URL, commit)."""
    found = set()
    for package in tomllib.loads(lock_text)['package']:
        source = package.get('source', '')
        if not source.startswith('git+'):
            continue
        match = re.fullmatch(r'git\+(https://[^?#]+?)(?:\.git)?\?rev=([0-9a-f]{1,40})#([0-9a-f]{40})', source)
        if not match or not match[3].startswith(match[2]):
            raise ValueError('Git dependency in Cargo.lock is not a revision pin: ' + package['name'])
        found.add((match[1], match[3]))
    return found


def validate_git_sources(inputs, lock_text):
    """The verified Git pins are exactly the Git sources the lock resolves."""
    pinned = {(re.sub(r'\.git$', '', item['url']), item['commit']) for item in inputs['git_patches']}
    locked = lock_git_sources(lock_text)
    if locked - pinned:
        raise ValueError('Git dependency in Cargo.lock without a verified source pin: '
                         + ', '.join(f'{url} {commit}' for url, commit in sorted(locked - pinned)))
    if pinned - locked:
        raise ValueError('Git source pin absent from Cargo.lock: '
                         + ', '.join(f'{url} {commit}' for url, commit in sorted(pinned - locked)))


def overlays(item):
    value = item.get('overlay', [])
    if isinstance(value, dict):
        return [value]
    if not isinstance(value, list) or not all(isinstance(step, dict) for step in value):
        raise ValueError('invalid overlay sequence: ' + item['path'])
    return value


def validate(root, site, tag=None):
    inputs = json.loads((root / 'ci/source-inputs.json').read_text())
    pending = [key for key, value in inputs['activation_requirements'].items() if value is not True]
    if pending:
        raise ValueError('source activation requirements remain open: ' + ', '.join(pending))
    for filename, key in [('Cargo.lock', 'retained_lock_sha256'), ('scripts/app-icon/Cargo.lock', 'icon_lock_sha256')]:
        if hashlib.sha256((root / filename).read_bytes()).hexdigest() != inputs['app'][key]:
            raise ValueError('retained lock mismatch: ' + filename)
    for target in ('x86_64-unknown-linux-gnu','aarch64-unknown-linux-gnu'):
        if not (root/'ci/toolchains'/f'{target}.json').is_file():
            raise ValueError('retained native Rust1.98.0+wasm identity unavailable: '+target)
    validate_sources(inputs)
    validate_git_sources(inputs, (root / 'Cargo.lock').read_text())
    if tag is not None:
        import sys
        sys.path.insert(0, str(site / 'scripts'))
        from source_version import source_version
        version = source_version(root)['version']
        if not re.fullmatch(r'0|[1-9][0-9]*', version.split('.')[0]) or not re.fullmatch(r'(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)', version):
            raise ValueError('standard release requires stable canonical SemVer')
        if tag != 'v' + version:
            raise ValueError('tag differs from actual shared package version')
        def git(*args):
            return subprocess.check_output(['git','-C',str(root),*args],text=True).strip()
        if git('rev-parse',tag+'^{commit}') != git('rev-parse','HEAD'):
            raise ValueError('tag does not bind source checkout')
        if git('status','--porcelain','--untracked-files=no'):
            raise ValueError('release source must be clean')
    return inputs


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--app',type=Path,required=True)
    parser.add_argument('--site',type=Path)
    parser.add_argument('--tag')
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--fetch-siblings',action='store_true')
    mode.add_argument('--fetch-development-sources', action='store_true',
                      help='fetch the pinned build inputs for a source checkout')
    parser.add_argument('--embedded-mini', action='store_true',
                        help='select the qualified embedded Mini source trees for a development fetch')
    args=parser.parse_args()
    try:
        if args.embedded_mini and not args.fetch_development_sources:
            raise ValueError('--embedded-mini requires --fetch-development-sources')
        if args.fetch_development_sources:
            if args.tag:
                raise ValueError('development source fetch does not accept a tag')
            directory = args.app / ('ci/embedded-mini' if args.embedded_mini else 'ci')
            inputs = json.loads((directory / 'source-inputs.json').read_text())
            validate_sources(inputs, embedded_mini=args.embedded_mini)
            if not args.embedded_mini:
                validate_git_sources(inputs, (args.app / 'Cargo.lock').read_text())
        else:
            inputs = validate(args.app, args.site, args.tag)
        if args.fetch_siblings or args.fetch_development_sources:
            if args.embedded_mini:
                prepare_embedded_workspace(args.app.resolve(), inputs)
            else:
                fetch_sources(args.app.resolve(), inputs, args.app.resolve().parent)
    except (ValueError, KeyError, OSError, subprocess.CalledProcessError) as e:
        parser.exit(1,str(e)+'\n')


def fetch_sources(app, inputs, parent):
    siblings = inputs['siblings']
    for item in siblings:
        path = parent / item['path']
        if path.exists() or path.is_symlink():
            raise ValueError('sibling output already exists: ' + str(path))
    # A missing ref or credential can fail any fetch. Only publish checkouts
    # after the entire set has passed identity verification.
    with tempfile.TemporaryDirectory(prefix='.erlkonig-source-', dir=parent) as temp:
        stage = Path(temp)
        for item in siblings:
            path = stage / item['path']
            if item['path'] == 'soma' and 'crate' in item:
                soma_input.fetch(path, item)
                continue
            subprocess.run(['git', 'init', '--quiet', str(path)], check=True)
            def git(*args):
                return subprocess.check_output(['git', '-C', str(path), *args], text=True).strip()
            git('fetch', '--depth=1', item['url'], item['commit'])
            git('checkout', '--quiet', '--detach', 'FETCH_HEAD')
            if git('rev-parse', 'HEAD') != item['commit'] or git('rev-parse', 'HEAD^{tree}') != item['tree']:
                raise ValueError('fetched source identity mismatch: ' + item['path'])
            for overlay in overlays(item):
                patch = (app / overlay['path']).resolve(strict=True)
                if hashlib.sha256(patch.read_bytes()).hexdigest() != overlay['sha256']:
                    raise ValueError('source overlay checksum mismatch')
                git('apply', '--index', '--binary', str(patch))
                if git('write-tree') != overlay['tree']:
                    raise ValueError('prepared source tree mismatch: ' + item['path'])
        for item in siblings:
            (stage / item['path']).rename(parent / item['path'])


def prepare_embedded_workspace(app, inputs):
    dest = app.parent / 'erlkonig-embedded-mini'
    if dest.exists() or dest.is_symlink():
        raise ValueError('embedded workspace output already exists: ' + str(dest))
    config = app / 'ci/embedded-mini'
    for name, key in [('Cargo.lock', 'retained_lock_sha256'), ('workspace.patch', 'workspace_patch_sha256')]:
        if hashlib.sha256((config / name).read_bytes()).hexdigest() != inputs['app'][key]:
            raise ValueError('embedded workspace input mismatch: ' + name)
    validate_git_sources(inputs, (config / 'Cargo.lock').read_text())

    with tempfile.TemporaryDirectory(prefix='.erlkonig-embedded-', dir=app.parent) as temp:
        stage = Path(temp) / 'profile'
        stage.mkdir()
        workspace = stage / 'erlkonig-app'
        workspace.mkdir()
        # Cargo discovers workspace ownership through the manifest location.
        # Only the manifests and lock belong to this alternate workspace.
        # Link ordinary crate sources, assets, examples and build scripts
        # back to the same checkout so edits are visible in both builds.
        tracked = subprocess.check_output(['git', '-C', str(app), 'ls-files', '-z']).decode().split('\0')
        links = set()
        for name in filter(None, tracked):
            parts = Path(name).parts
            if parts[0] == 'crates' and len(parts) >= 3:
                links.add(Path(*parts[:3]))
            else:
                links.add(Path(parts[0]))
        for relative in sorted(links):
            target = workspace / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            if relative == Path('Cargo.lock'):
                shutil.copyfile(config / 'Cargo.lock', target)
            elif relative.name == 'Cargo.toml':
                shutil.copyfile(app / relative, target)
            else:
                target.symlink_to(app / relative)
        subprocess.run(['git', 'apply', '--no-index', str(config / 'workspace.patch')], cwd=workspace, check=True)
        fetch_sources(app, inputs, stage)
        stage.rename(dest)
    print(dest / 'erlkonig-app/Cargo.toml')
if __name__=='__main__': main()
