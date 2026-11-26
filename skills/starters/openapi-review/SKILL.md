---
version: 2
description: Review an OpenAPI change for breaking changes, auth, and schema drift.
when_to_use: changing an OpenAPI/Swagger spec or generated client
triggers: [openapi, swagger, api, schema, client]
success_criteria: [Breaking changes are called out, Auth and error schemas are checked, Generated clients stay in sync]
artifacts: [api-review.md]
allowed-tools: [read_file, grep, glob, web_fetch]
context: inline
---

## OpenAPI review workflow

1. Diff the spec and identify removed or renamed operations, fields, and enums.
2. Check request/response schemas, required fields, nullable values, and error shapes.
3. Check auth, pagination, and rate-limit behavior for new endpoints.
4. Confirm generated clients and fixtures are regenerated.
5. Report breaking changes first, with the affected operation and a migration note.
