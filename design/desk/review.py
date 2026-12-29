# /// script
# requires-python = ">=3.10"
# dependencies = ["playwright==1.66.1"]
# ///
"""uv run design/desk/review.py [edited.bleed] — no hosted project or agent session."""
import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from urllib.request import urlopen

from playwright.sync_api import sync_playwright

sys.dont_write_bytecode = True
import lanes
import phrases
from layers import ROOT, components, metrics, palette, study

BUILD = ROOT / 'build'
SCORE = ROOT / 'examples/centrifuge_band.mz'
SIZES = ((800, 560), (1440, 900))
STUDIES = {'Phrases': phrases.arrange, 'Lanes': lanes.arrange}
ORIGIN = 'http://127.0.0.1/'


def editor_assets():
    # Use the published app unmodified. Only the pinned static files are needed;
    # the browser isn't allowed to contact the site, including during import.
    cache = ROOT / '.tools/bleed'
    cache.mkdir(parents=True, exist_ok=True)

    def asset(line):
        digest, name = line.split()
        path = cache / digest
        if path.exists():
            data = path.read_bytes()
        else:
            with urlopen('https://bleed.build/' + name, timeout=30) as response:
                data = response.read()
        if hashlib.sha256(data).hexdigest() != digest:
            raise SystemExit(f'Bleed asset changed: {name}. Review the new editor before updating editor.sha256.')
        if not path.exists():
            path.write_bytes(data)
        return ORIGIN + name, data

    with ThreadPoolExecutor(max_workers=6) as pool:
        return dict(pool.map(asset, Path(__file__).with_name('editor.sha256').read_text().splitlines()))


def editor(browser, assets):
    page = browser.new_page(offline=True, service_workers='block')

    def local(route):
        url = route.request.url.partition('?')[0]
        if url not in assets:
            return route.abort()
        mime = {'.wasm': 'application/wasm', '.js': 'text/javascript', '.css': 'text/css',
                '.woff2': 'font/woff2', '': 'text/html'}[Path(url).suffix]
        route.fulfill(body=assets[url], content_type=mime)

    page.route('**/*', local)
    page.goto(ORIGIN + 'app?new=1&sample=empty')
    page.wait_for_function('window.__bdDebug?.isReady')
    page.evaluate('document.fonts.ready.then(() => true)')

    def rpc(command, **params):
        reply = page.evaluate('([cmd, p]) => window.__bdDebug.rpc(cmd, p)', [command, params])
        if not reply['ok']:
            raise RuntimeError(f'{command}: {reply["error"]}')
        return reply['result']

    return rpc


def create(rpc, song):
    rpc('doc.update', name='BMZ · Arrange')
    rpc('batch.run', commands=[dict(cmd='token.set', params=dict(name=name, kind=kind, value=value))
                               for kind, tokens in [('color', palette()), ('number', metrics)]
                               for name, value in tokens.items()])
    rpc('node.create_tree', tree=components())
    for row, (w, h) in enumerate(SIZES):
        for col, (name, arrange) in enumerate(STUDIES.items()):
            tree = study(f'{name} {w}', arrange, w, h, song)
            tree.update(x=col * (w + 64), y=240 + row * 624)
            result = rpc('node.create_tree', tree=tree, select=False)
            for issue in result['lint']['findings']:
                if issue['tier'] == 'hard':
                    print(tree['name'], issue['rule'], issue['node_name'], issue['message'])
    rpc('viewport.zoom_to', padding=32)
    return base64.b64decode(rpc('export.bleed_base64')['bleed_base64'])


def export(rpc, document, out):
    rpc('import.bleed_base64', bleed_base64=base64.b64encode(document).decode(), replace_doc=True)
    frames = {node['name']: node for node in rpc('tree.get', depth=1).get('children', [])}
    expected = {'Components'} | {f'{name} {w}' for name in STUDIES for w, _ in SIZES}
    if missing := expected - frames.keys():
        raise SystemExit('Missing review frames: ' + ', '.join(sorted(missing)))
    print('Reopened', rpc('doc.stats')['live_nodes'], 'layers')
    for w, h in SIZES:
        for name in STUDIES:
            node = frames[f'{name} {w}']
            png = rpc('render.png', id=node['id'], scale=1)
            if (png['width'], png['height']) != (w, h):
                raise ValueError(f'{node["name"]} must be {w}×{h} for comparison')
            (out / f'{name}-{w}.png').write_bytes(base64.b64decode(png['png_base64']))
    board = frames['Components']['id']
    controls = rpc('tree.get', id=board, depth=1)['children']
    control = next((node for node in controls if node['kind'] == 'frame' and node['name'] == 'Playback'), None)
    if not control:
        raise SystemExit('Keep the Playback control in Components for Blood export.')
    (out / 'components.png').write_bytes(base64.b64decode(rpc('render.png', id=board)['png_base64']))
    (out / 'tokens.json').write_text(rpc('export.dtcg')['dtcg'])
    (out / 'play.blood').write_text(rpc('export.code', id=control['id'], lang='blood')['code'])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('edited', nargs='?', type=Path, help='review a saved copy instead of regenerating the studies')
    args = parser.parse_args()
    chrome = next((shutil.which(n) for n in ('google-chrome-stable', 'google-chrome', 'chromium') if shutil.which(n)), None)
    if not chrome or not (BUILD / 'bmz-desk').is_file():
        parser.error('Install Chrome or Chromium and run make studio first.')
    assets = editor_assets()
    out = Path(tempfile.mkdtemp(dir=BUILD, prefix='desk-review-'))
    with sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=chrome, args=['--enable-unsafe-swiftshader'])
        if args.edited:
            document = args.edited.read_bytes()
        else:
            song = json.loads(subprocess.check_output([BUILD / 'bmz', 'eval', SCORE, '--json']))
            document = create(editor(browser, assets), song)
            (out / 'Arrange.bleed').write_bytes(document)
        # Render the saved file in a fresh context, not the in-memory authoring tree.
        export(editor(browser, assets), document, out)
        browser.close()
    with tempfile.TemporaryDirectory() as home:
        env = dict(PATH=os.environ['PATH'], HOME=home, XDG_RUNTIME_DIR=home, LC_ALL='C.UTF-8')
        for w, h in SIZES:
            for view in ('Structure', 'Performance'):
                subprocess.run([BUILD / 'bmz-desk', SCORE, '--silent', '--no-daemon', '--size', f'{w}x{h}',
                                '--scene', view.lower(), '--check-render', out / f'{view}-{w}.png'], check=True, env=env)
    shutil.copyfile(Path(__file__).with_name('compare.html'), out / 'index.html')
    print((out / 'index.html').as_uri())


if __name__ == '__main__':
    main()
