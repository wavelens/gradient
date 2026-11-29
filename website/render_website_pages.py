# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
# SPDX-License-Identifier: AGPL-3.0-only

import sys
import tomllib
from pathlib import Path

from jinja2 import Environment, FileSystemLoader, StrictUndefined

LANGUAGE_PREFIXES = {"en": "/", "de": "/de/"}
PAGES = {
    "home": ("home.html", ""),
    "impressum": ("legal_notice_page.{lang}.html", "impressum/"),
    "privacy": ("privacy_policy.{lang}.html", "privacy/"),
}


def load_strings(website: Path, lang: str) -> dict:
    with open(website / "translation_strings" / f"{lang}.toml", "rb") as file:
        return tomllib.load(file)


def page_urls(lang: str) -> dict:
    return {name: LANGUAGE_PREFIXES[lang] + path for name, (_, path) in PAGES.items()}


def other_language(lang: str) -> str:
    return next(other for other in LANGUAGE_PREFIXES if other != lang)


def render_page(env: Environment, website: Path, lang: str, name: str) -> str:
    template, _ = PAGES[name]
    switch_lang = other_language(lang)
    return env.get_template(template.format(lang=lang)).render(
        t=load_strings(website, lang),
        lang=lang,
        page=name,
        urls=page_urls(lang),
        switch_lang=switch_lang,
        switch_url=page_urls(switch_lang)[name],
    )


def write_page(output: Path, url: str, html: str) -> None:
    target = output / url.lstrip("/") / "index.html"
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(html)


def main(website: Path, output: Path) -> None:
    env = Environment(
        loader=FileSystemLoader(website / "templates"),
        autoescape=True,
        undefined=StrictUndefined,
        trim_blocks=True,
        lstrip_blocks=True,
    )
    for lang in LANGUAGE_PREFIXES:
        for name in PAGES:
            write_page(output, page_urls(lang)[name], render_page(env, website, lang, name))


if __name__ == "__main__":
    main(Path(sys.argv[1]), Path(sys.argv[2]))
