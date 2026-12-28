"""Select CI jobs from the exact checkout being tested (including PR merges)."""

import subprocess
import sys

SHARED_FILES = {
    b'src/app_paths.rs',
    b'rust-toolchain', b'rust-toolchain.toml', b'rustfmt.toml', b'.rustfmt.toml',
    b'clippy.toml', b'.clippy.toml', b'scripts/verify-registry-vendor.py',
    b'scripts/ci_scope.py', b'scripts/test_ci_scope.py', b'scripts/package-release.sh',
}


def classify(paths):
    chat = worker = False
    for path in paths:
        if path.startswith(b'llxprt-chat/'):
            chat = True
        elif path in SHARED_FILES or path.startswith((b'.cargo/', b'.github/workflows/', b'registry-vendor/')):
            return True, True
        else:
            worker = True
    return chat, worker


def scope(base):
    # Schedules and tags have no comparison base. New or rewritten branches
    # may lack a usable before SHA. Never skip checks on an unknown diff.
    if not base or not base.strip('0'):
        return True, True
    diff = subprocess.run(
        ['git', 'diff', '--name-only', '-z', '--no-renames', base, 'HEAD', '--'],
        stdout=subprocess.PIPE,
    )
    if diff.returncode or not diff.stdout:
        return True, True
    return classify(diff.stdout.rstrip(b'\0').split(b'\0'))


if __name__ == '__main__':
    chat, worker = scope(sys.argv[1])
    print(f'chat={str(chat).lower()}')
    print(f'worker={str(worker).lower()}')
