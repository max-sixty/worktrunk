---
title: "Code Signing Policy"
description: "Windows code signing, release approval, and privacy."
sidebar:
  order: 27
---
Worktrunk's Windows binaries released after v0.84.0 are signed with SignPath Foundation's certificate, through its open-source program.

## Why signing matters

[Authenticode](https://learn.microsoft.com/en-us/windows-hardware/drivers/install/authenticode) signatures identify a binary's publisher and verify that it has not changed since signing.

## Signing certificate

> Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/).

SignPath holds the private key in a hardware security module; maintainers do not have access to it.

## What is signed

The signing pipeline covers `wt.exe` and `git-wt.exe` in the `x86_64-pc-windows-msvc` archive on [GitHub Releases](https://github.com/max-sixty/worktrunk/releases), also distributed through winget. Both executables carry the product name Worktrunk and the release's version in their file properties, and SignPath signs them only when both match.

## Build and signing pipeline

The [`release` workflow](https://github.com/max-sixty/worktrunk/blob/main/.github/workflows/release.yaml) builds tagged commits with [cargo-dist](https://axodotdev.github.io/cargo-dist/) on GitHub-hosted runners. It submits the Windows archive to SignPath and publishes the release only once SignPath has signed it.

## Project roles

[@max-sixty](https://github.com/max-sixty) holds all signing roles:

- **Author**: commits code and tags releases.
- **Reviewer**: reviews external contributions before release.
- **Approver**: authorizes signing requests.

Maintainers with signing authority use multi-factor authentication on GitHub and SignPath.

## Release approval

Under this policy, each signing request requires manual approval after confirming that the artifact was built from the repository's tagged commit.

## Privacy

Worktrunk collects no telemetry or analytics. This program will not transfer any information to other networked systems unless specifically requested by the user or the person installing or operating it.

Worktrunk reaches the network through the tools it runs for the user, such as Git, forge CLIs (`gh`, `glab`), the configured LLM command and hooks. The privacy policies of the services those tools contact apply. `wt config show --full` also asks GitHub's API for the latest release, under [GitHub's privacy statement](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement).

## Reporting a problem

Report suspected tampering or antivirus detections on official release artifacts by [opening an issue](https://github.com/max-sixty/worktrunk/issues). Suspected Defender false positives can also be submitted to [Microsoft for review](https://www.microsoft.com/en-us/wdsi/filesubmission).
