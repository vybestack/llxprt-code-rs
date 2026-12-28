"""One-off local import from trusted, stopped installations. No runtime dependency."""
import os
from pathlib import Path
import shutil
import sys


def copy(source, target):
    if source.is_symlink():
        raise ValueError(f'Refusing link: {source}')
    if source.is_dir():
        target.mkdir(mode=0o700)
        for child in source.iterdir():
            copy(child, target / child.name)
    elif source.is_file():
        target.parent.mkdir(mode=0o700, exist_ok=True)
        with source.open('rb') as reader, target.open('xb') as writer:
            shutil.copyfileobj(reader, writer)
    else:
        raise ValueError(f'Not a regular file: {source}')


if __name__ == '__main__':
    os.umask(0o077)
    old, chat, new = map(Path, sys.argv[1:])
    for root in (old, chat, new):
        if not root.is_absolute() or root.is_symlink():
            sys.exit('Use absolute paths, not links')
    if not old.is_dir() or any(new.resolve().is_relative_to(p.resolve()) for p in (old, chat)):
        sys.exit('Expected an existing config and a separate destination')
    new.mkdir(mode=0o700, parents=True)
    try:
        for key in ('profiles', 'connections.json', 'code-rs-sessions', 'ui-prefs.json'):
            if (old / key).exists():
                copy(old / key, new / key)
        if (chat / 'prefs.json').exists():
            copy(chat / 'prefs.json', new / 'chat/prefs.json')
    except Exception:
        print('Incomplete copy; inspect destination before use.', file=sys.stderr)
        raise
