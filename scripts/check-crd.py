import sys, yaml, json
ok = True
for path in sys.argv[1:]:
    for doc in yaml.safe_load_all(open(path)):
        if doc is None:
            continue
        where = f"{path}: {doc.get('kind')} {doc.get('metadata', {}).get('name')}"
        def bad(msg):
            global ok
            print(f"::error file={path}::{where}: {msg}")
            ok = False
        if doc.get("apiVersion") != "apiextensions.k8s.io/v1":
            bad(f"apiVersion is {doc.get('apiVersion')!r}, expected apiextensions.k8s.io/v1")
            continue
        if doc.get("kind") != "CustomResourceDefinition":
            bad(f"kind is {doc.get('kind')!r}")
            continue
        spec = doc.get("spec") or {}
        names = spec.get("names") or {}
        for key in ("group", "scope", "versions"):
            if not spec.get(key):
                bad(f"spec.{key} is missing")
        for key in ("kind", "plural"):
            if not names.get(key):
                bad(f"spec.names.{key} is missing")
        # The name must be exactly plural.group, or the API server rejects it.
        want = f"{names.get('plural')}.{spec.get('group')}"
        if doc.get("metadata", {}).get("name") != want:
            bad(f"metadata.name should be {want!r}")
        if spec.get("scope") not in ("Namespaced", "Cluster"):
            bad(f"spec.scope is {spec.get('scope')!r}")
        served = [v for v in spec.get("versions") or [] if v.get("served")]
        storage = [v for v in spec.get("versions") or [] if v.get("storage")]
        if not served:
            bad("no version is served")
        if len(storage) != 1:
            bad(f"exactly one version must be the storage version, found {len(storage)}")
        for v in spec.get("versions") or []:
            schema = (v.get("schema") or {}).get("openAPIV3Schema")
            if not isinstance(schema, dict):
                bad(f"version {v.get('name')} has no structural openAPIV3Schema")
                continue
            if schema.get("type") != "object":
                bad(f"version {v.get('name')}: root schema type is {schema.get('type')!r}, must be object")
            try:
                json.dumps(schema)
            except (TypeError, ValueError) as e:
                bad(f"version {v.get('name')}: schema is not JSON-serialisable: {e}")
        print(f"ok {where}: group={spec.get('group')} scope={spec.get('scope')} "
              f"versions={[v.get('name') for v in spec.get('versions') or []]}")
sys.exit(0 if ok else 1)
