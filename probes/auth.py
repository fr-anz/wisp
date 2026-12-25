#!/usr/bin/env python3
"""Check public OIDC discovery and local callback availability without signing in."""
import json
import socket
import urllib.request

issuer = "https://auth.openai.com"
with urllib.request.urlopen(issuer + "/.well-known/openid-configuration", timeout=10) as response:
    config = json.load(response)
for key, suffix in {
    "issuer": "",
    "authorization_endpoint": "/api/accounts/authorize",
    "token_endpoint": "/api/accounts/oauth/token",
}.items():
    if config.get(key) != issuer + suffix:
        raise SystemExit(f"Review {key} against the open-source sign-in guide")
with socket.socket() as listener:
    listener.bind(("127.0.0.1", 0))
    listener.listen(1)
print("PASS  public OpenID endpoints and loopback bind only. Plan access unverified.")
