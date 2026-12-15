"""Check rendered local links and the application release index. Requires Pandoc and Python 3.11+."""
from html.parser import HTMLParser
from pathlib import Path
import re
import subprocess
import tomllib
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parents[1]


class Page(HTMLParser):
    def __init__(self):
        super().__init__()
        self.links = []
        self.ids = set()

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if 'id' in attrs:
            self.ids.add(attrs['id'])
        for key in ('href', 'src'):
            if attrs.get(key):
                self.links.append(attrs[key])


def check_versions(release_tag=None):
    package = tomllib.loads(Path('Cargo.toml').read_text())['package']
    version = package['version']
    lock = tomllib.loads(Path('Cargo.lock').read_text())['package']
    if [p['version'] for p in lock if p['name'] == package['name']] != [version]:
        raise SystemExit('Package version and Cargo.lock disagree')
    notes = Path('docs/changelog')
    entries = []
    for path in notes.glob('*.md'):
        if not re.fullmatch(r'v(?:0|[1-9]\d*)(?:\.(?:0|[1-9]\d*)){2}(?:-unreleased)?', path.stem):
            raise SystemExit(f'Expected vX.Y.Z.md or vX.Y.Z-unreleased.md: {path}')
        text = path.read_text().splitlines()
        if not text or text[0] != f'# {path.stem}' or not any(x.startswith('- ') for x in text):
            raise SystemExit(f'Missing version heading or change notes: {path}')
        entries.append(path.stem)

    def number(v):
        return tuple(map(int, v[1:].removesuffix('-unreleased').split('.')))

    entries.sort(key=number, reverse=True)
    pending = [v for v in entries if v.endswith('-unreleased')]
    if pending and (pending != entries[:1] or len(entries) < 2 or number(pending[0]) <= number(entries[1])):
        raise SystemExit('Only one unreleased version, newer than every release, is allowed')
    if release_tag is not None and (pending or release_tag != 'v' + version):
        raise SystemExit('Tag must match the finalized application version')
    index = ['# 변경 기록', ''] + [f'- [{v}]({notes}/{v}.md)' for v in entries]
    if entries[:len(pending) + 1] != pending + ['v' + version] or Path('changelog.md').read_text().splitlines() != index:
        raise SystemExit(f'Index every change note once, newest first, with current release v{version}')
    return version


def main():
    if Path.cwd().resolve() != ROOT:
        raise SystemExit('Run from the repository root')
    version = check_versions()
    pages = {}
    for path in [*ROOT.glob('*.md'), *(ROOT / 'docs').rglob('*.md')]:
        page = Page()
        page.feed(subprocess.check_output(['pandoc', '-f', 'gfm', '-t', 'html5', str(path)], text=True))
        pages[path] = page
    errors = []
    for path, page in pages.items():
        for link in page.links:
            url = urlsplit(link)
            if url.scheme or url.netloc or url.path.startswith('/'):
                continue
            target = (path.parent / unquote(url.path)).resolve() if url.path else path
            if (not target.is_relative_to(ROOT) or not target.exists() or
                    (url.fragment and target in pages and unquote(url.fragment) not in pages[target].ids)):
                errors.append(f'{path.relative_to(ROOT)}: {link}')
    if errors:
        raise SystemExit('\n'.join(errors))
    print(f'{len(pages)} documents; fediverse.kr v{version}')


if __name__ == '__main__':
    main()
