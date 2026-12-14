"""Publish validated public inputs only. Promote the CDN manifest last."""

import hashlib
import json
import os
from pathlib import Path
import sys

from activate import validate


def publish(folder, client, bucket, prefix=""):
    folder = folder.resolve(strict=True)
    manifest = validate(folder)
    root = (prefix.strip("/") + "/").lstrip("/") + "canada/health/"
    key = root + "manifest.json"
    obj = {"Bucket": bucket, "Key": key}
    body = (folder / "manifest.json").read_bytes()
    try:
        old = client.get_object(**obj)
    except client.exceptions.NoSuchKey:
        condition = {"IfNoneMatch": "*"}
    else:
        previous = old["Body"].read()
        if previous == body:
            return
        if json.loads(previous)["built"] >= manifest["built"]:
            raise ValueError("Refusing to replace a newer or conflicting release")
        condition = {"IfMatch": old["ETag"]}

    for kind, meta in manifest["partitions"].items():
        digest = meta["sha256"]
        data = (folder / f"{kind}.json.gz").read_bytes()
        part = {"Bucket": bucket, "Key": root + digest + ".json.gz"}
        if hashlib.sha256(data).hexdigest() != digest:
            raise ValueError("Partition changed during publication")
        client.put_object(
            **part,
            Body=data,
            ContentType="application/octet-stream",
            CacheControl="public, max-age=31536000, immutable",
        )
        if hashlib.sha256(client.get_object(**part)["Body"].read()).hexdigest() != digest:
            raise ValueError("Uploaded partition failed verification")
    client.put_object(
        **obj, **condition, Body=body, ContentType="application/json", CacheControl="no-cache"
    )
    print("Published", key, manifest["built"])


if __name__ == "__main__":
    import boto3
    from botocore.config import Config

    client = boto3.client(
        "s3",
        endpoint_url=os.environ["R2_ENDPOINT"],
        region_name="auto",
        aws_access_key_id=os.environ["R2_ACCESS_KEY_ID"],
        aws_secret_access_key=os.environ["R2_SECRET_ACCESS_KEY"],
        config=Config(request_checksum_calculation="when_required"),
    )
    publish(Path(sys.argv[1]), client, os.environ["R2_BUCKET"], os.getenv("R2_PREFIX", ""))
