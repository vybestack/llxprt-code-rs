"""One-off local import from trusted, stopped installations. No runtime dependency."""
import os
from pathlib import Path
import shutil
import sys
import tempfile


JS_ARTIFACTS = {
    'node_modules', '.bun', 'bun.lock', 'bun.lockb', 'bunfig.toml',
    'package.json', 'package-lock.json', 'pnpm-lock.yaml', 'yarn.lock',
}


def seed_prompts(root):
    if not root.is_absolute() or not root.is_dir() or root.is_symlink():
        raise ValueError(f'Expected an existing, non-linked config directory: {root}')
    templates = Path(__file__).resolve().parents[1] / 'prompts/default'
    sources = sorted(templates.glob('*.md'))
    if not sources or templates.is_symlink() or templates.parent.is_symlink():
        raise ValueError('Missing or linked default templates')
    directory = root / 'prompts/default'
    for path in (directory.parent, directory):
        if path.is_symlink():
            raise ValueError(f'Refusing link: {path}')
        path.mkdir(mode=0o700, exist_ok=True)
    created = 0
    with tempfile.TemporaryDirectory(dir=directory) as stage:
        for src in sources:
            dst = directory / src.name
            if src.is_symlink() or not src.is_file() or dst.is_symlink():
                raise ValueError(f'Invalid template: {src.name}')
            if not os.path.lexists(dst):
                draft = Path(stage) / src.name
                copy(src, draft)
                os.link(draft, dst)
                created += 1
            if not dst.is_file():
                raise ValueError(f'Not a regular prompt file: {dst}')
    print(f'{directory}: {len(sources)} templates, {created} added')


def copy(source, target):
    if source.is_symlink():
        raise ValueError(f'Refusing link: {source}')
    if source.is_dir():
        target.mkdir(mode=0o700)
        for child in source.iterdir():
            if child.name.lower() in JS_ARTIFACTS:
                continue
            if source.name == 'profiles' and (child.suffix != '.json' or child.is_dir()):
                continue
            copy(child, target / child.name)
    elif source.is_file():
        target.parent.mkdir(mode=0o700, exist_ok=True)
        with source.open('rb') as reader, target.open('xb') as writer:
            shutil.copyfileobj(reader, writer)
    else:
        raise ValueError(f'Not a regular file: {source}')


def migrate(old, chat, new):
    for root in (old, chat, new):
        if not root.is_absolute() or root.is_symlink():
            raise ValueError('Use absolute paths, not links')
    for source in (old, chat):
        if (new.resolve().is_relative_to(source.resolve()) or
                source.resolve().is_relative_to(new.resolve())):
            raise ValueError('Source and destination must be separate')
    if not old.is_dir():
        raise ValueError(f'Missing source config: {old}')

    # The new chat can already have saved preferences while using an old worker.
    # Never combine two session stores or replace any destination data.
    plan = []
    for key in ('profiles', 'connections.json', 'code-rs-sessions', 'ui-prefs.json'):
        src, dst = old / key, new / key
        if os.path.lexists(dst):
            raise ValueError(f'Refusing to merge existing data: {dst}')
        if os.path.lexists(src):
            if key.endswith('.json') and not src.is_file():
                raise ValueError(f'Expected a file: {src}')
            plan.append((src, dst))
    prefs = new / 'chat/prefs.json'
    if prefs.parent.is_symlink() or prefs.is_symlink():
        raise ValueError('Refusing linked chat preferences')
    if prefs.exists():
        if not prefs.is_file():
            raise ValueError(f'Not a regular file: {prefs}')
        print('Keeping existing chat preferences.')
    elif os.path.lexists(chat / 'prefs.json'):
        if not (chat / 'prefs.json').is_file():
            raise ValueError('Expected a chat preferences file')
        plan.append((chat / 'prefs.json', prefs))
    if not plan:
        raise ValueError('No data to import')

    new.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=new, prefix='.import-') as stage:
        for src, dst in plan:
            copy(src, Path(stage) / dst.name)
        seed_prompts(new)
        for _, dst in plan:
            dst.parent.mkdir(mode=0o700, exist_ok=True)
            if dst.parent.is_symlink() or os.path.lexists(dst):
                raise ValueError(f'Destination changed: {dst}')
            (Path(stage) / dst.name).rename(dst)
            print(f'Imported {dst.relative_to(new)}')


if __name__ == '__main__':
    os.umask(0o077)
    try:
        if sys.argv[1:2] == ['--prompts-only']:
            if len(sys.argv) == 3:
                seed_prompts(Path(sys.argv[2]))
            elif len(sys.argv) == 2 and sys.platform == 'darwin':
                seed_prompts(Path.home() / 'Library/Application Support/llxprt-code-rs')
            else:
                sys.exit('Usage: import-local.py --prompts-only CONFIG_DIRECTORY')
        elif len(sys.argv) == 4:
            migrate(*map(Path, sys.argv[1:]))
        else:
            sys.exit('Usage: import-local.py OLD_CONFIG OLD_CHAT NEW_CONFIG')
    except (OSError, ValueError) as error:
        sys.exit(f'Import stopped: {error}')
