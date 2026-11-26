---
version: 2
description: Review Kubernetes/Helm changes for rollout, security, and resource safety.
when_to_use: changing manifests, Helm charts, or kustomize overlays
triggers: [kubernetes, k8s, helm, manifest, deployment]
success_criteria: [Rollout and rollback are safe, Security context and limits are checked, Resource requests are set]
artifacts: [k8s-review.md]
allowed-tools: [read_file, grep, glob, run_shell]
context: inline
---

## Kubernetes review workflow

1. Check images, tags, probes, and rollout strategy.
2. Check security context, service accounts, RBAC, and network policy.
3. Check CPU/memory requests and limits, and PVC/stateful impacts.
4. Validate with `kubectl diff` or `helm template` where possible.
5. Report risky changes with the resource and a concrete fix.
