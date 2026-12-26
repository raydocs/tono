"""What a test package would make public: contents.py <folder with its files>

Fails on a private key or an access token. Prints every email and public IPv4
address found, for a person to read before the download is handed out.
"""

import ipaddress
import os
import re
import sys

KEYS = re.compile(rb"-----BEGIN [A-Z ]*PRIVATE KEY-----\s*[A-Za-z0-9+/=]{40}|gh[opsu]_[A-Za-z0-9]{36}|github_pat_\w{40}")
EMAIL = re.compile(rb"[A-Za-z0-9._%+-]{2,40}@[A-Za-z0-9-]{2,40}(?:\.[a-z]{2,12}){1,3}")
IPV4 = re.compile(rb"(?<![\d.])\d{1,3}(?:\.\d{1,3}){3}(?![\d.])")


def public(text):
    try:
        return ipaddress.ip_address(text.decode()).is_global
    except ValueError:
        return False


bad = False
for folder, _, names in os.walk(sys.argv[1]):
    for name in names:
        with open(os.path.join(folder, name), "rb") as file:
            data = file.read()
        keys = len(KEYS.findall(data))
        bad = bad or keys > 0
        print("CONTENTS", name, f"{len(data)} bytes, {keys} keys or tokens")
        print("CONTENTS  emails", sorted({m.decode() for m in EMAIL.findall(data)}))
        print("CONTENTS  addresses", sorted({m.decode() for m in IPV4.findall(data) if public(m)}))
sys.exit(bad)
