#!/usr/bin/env python3
"""Convert lab embedding npz + qrels.csv into a raw dump for the
env-gated T08 corpus test. The dump is local evidence input only and
must never be committed (corpus-derived).

Usage:
  preprocess_dump.py --npz <rubq-embedding-vectors.npz> \
      --qrels <qrels.csv> --out <dir> [--max-queries 100]
"""
import argparse
import csv
import hashlib
import json
import os

import numpy as np


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--npz", required=True)
    ap.add_argument("--qrels", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--max-queries", type=int, default=100)
    args = ap.parse_args()

    os.makedirs(args.out, exist_ok=True)
    data = np.load(args.npz, allow_pickle=True)
    corpus = np.asarray(data["corpus_vectors"], dtype="<f4")
    queries = np.asarray(data["query_vectors"], dtype="<f4")
    corpus_ids = [str(x) for x in data["corpus_ids"]]
    query_ids = [str(x) for x in data["query_ids"]]
    dims = int(corpus.shape[1])
    n_queries = min(args.max_queries, len(query_ids))
    queries = queries[:n_queries]
    query_ids = query_ids[:n_queries]

    corpus.tofile(os.path.join(args.out, "corpus.bin"))
    queries.tofile(os.path.join(args.out, "query.bin"))
    with open(os.path.join(args.out, "corpus_ids.tsv"), "w") as fh:
        fh.write("\n".join(corpus_ids) + "\n")
    with open(os.path.join(args.out, "query_ids.tsv"), "w") as fh:
        fh.write("\n".join(query_ids) + "\n")

    doc_index = {doc_id: i for i, doc_id in enumerate(corpus_ids)}
    kept_queries = set(query_ids)
    rows = 0
    with open(os.path.join(args.out, "qrels.tsv"), "w") as out:
        with open(args.qrels, newline="") as fh:
            for row in csv.DictReader(fh):
                qid, doc_id, score = row["query_id"], row["doc_id"], row["score"]
                if qid not in kept_queries or doc_id not in doc_index:
                    continue
                out.write(f"{qid}\t{doc_index[doc_id]}\t{score}\n")
                rows += 1

    meta = {
        "dims": dims,
        "n_corpus": int(corpus.shape[0]),
        "n_queries": n_queries,
        "qrels_rows": rows,
        "source_npz_sha256": hashlib.sha256(open(args.npz, "rb").read()).hexdigest(),
        "source_npz": os.path.abspath(args.npz),
    }
    with open(os.path.join(args.out, "meta.json"), "w") as fh:
        json.dump(meta, fh, indent=1)
    print(json.dumps(meta))


if __name__ == "__main__":
    main()
