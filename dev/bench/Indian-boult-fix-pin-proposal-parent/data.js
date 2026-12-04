window.BENCHMARK_DATA = {
  "lastUpdate": 1796361443559,
  "repoUrl": "https://github.com/ava-labs/firewood",
  "entries": {
    "C-Chain Reexecution with Firewood": [
      {
        "commit": {
          "author": {
            "name": "Indian-boult",
            "username": "Indian-boult",
            "email": "64060864+Indian-boult@users.noreply.github.com"
          },
          "committer": {
            "name": "Indian-boult",
            "username": "Indian-boult",
            "email": "64060864+Indian-boult@users.noreply.github.com"
          },
          "id": "820df275d4c2d1f8cc9fa577622ec84113033731",
          "message": "fix(storage)!: keep a proposal's committed parent alive while it is open\n\nA proposal shares the nodes it did not change with its committed parent,\nand nothing held that parent. Once the parent and the revision after it\nwere reaped, the shared nodes were freed and reused, and reads through\nthe proposal returned data from later commits with no error.\n\nImmutableProposal, Propose and NodeStoreParent are generic over storage\nand hash mode, like Recon and Reconstructed. NodeStoreParent::Committed\nholds the parent revision's Arc, so reaping stops at that revision while\nthe proposal is alive. A reparented proposal holds the revision its\nparent proposal now lives in. The parent's CommittedId and root hash are\nread from the held revision.\n\nA new ProposalSource trait builds the parent from the caller's Arc, the\nway ReconstructionSource::committed_anchor does. NodeStore::new and the\nDb methods that build a proposal take that Arc, so every committed\nparent is held from the moment the proposal exists, including the\nproposal commit_with_rebase rebuilds on the latest revision.\ncommit_with_rebase reads the old parent from the proposal through\ncommitted_parent instead of looking it up by hash.\n\nBreaking changes in firewood-storage. ImmutableProposal, Propose and\nNodeStoreParent take <S, H> parameters, and NodeStoreParent::Committed\nholds an Arc of the revision. Parentable::as_nodestore_parent moves to\nProposalSource and takes the parent's Arc. NodeStore::new and\nNodeStore<Committed>::fix take an Arc of the parent. commit_reparent\ntakes the committed revision instead of its CommittedId.\ncommitted_parent replaces committed_parent_hash, and CommittedParentHash\nand empty_committed_sibling are removed. NodeStoreParent, ProposalSource\nand the CommittedNodeStore, MutableProposalNodeStore and\nImmutableProposalNodeStore aliases are exported.\n\nBreaking changes in firewood. merge_key_value_range_with_parent and\napply_change_proof_to_parent take an Arc of the parent.\n\nFixes #2245",
          "timestamp": "2026-11-28T07:34:41Z",
          "url": "https://github.com/ava-labs/firewood/commit/820df275d4c2d1f8cc9fa577622ec84113033731"
        },
        "date": 1796341096192,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - mgas/s",
            "value": 150.3496374577434,
            "unit": "mgas/s"
          },
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - ms/ggas",
            "value": 6651.163361009471,
            "unit": "ms/ggas"
          },
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - block_parse_ms/ggas",
            "value": 115.94015857126064,
            "unit": "block_parse_ms/ggas"
          },
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - block_verify_ms/ggas",
            "value": 6.599856309132366,
            "unit": "block_verify_ms/ggas"
          },
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - block_accept_ms/ggas",
            "value": 6524.070610750453,
            "unit": "block_accept_ms/ggas"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Indian-boult",
            "username": "Indian-boult",
            "email": "64060864+Indian-boult@users.noreply.github.com"
          },
          "committer": {
            "name": "Indian-boult",
            "username": "Indian-boult",
            "email": "64060864+Indian-boult@users.noreply.github.com"
          },
          "id": "820df275d4c2d1f8cc9fa577622ec84113033731",
          "message": "fix(storage)!: keep a proposal's committed parent alive while it is open\n\nA proposal shares the nodes it did not change with its committed parent,\nand nothing held that parent. Once the parent and the revision after it\nwere reaped, the shared nodes were freed and reused, and reads through\nthe proposal returned data from later commits with no error.\n\nImmutableProposal, Propose and NodeStoreParent are generic over storage\nand hash mode, like Recon and Reconstructed. NodeStoreParent::Committed\nholds the parent revision's Arc, so reaping stops at that revision while\nthe proposal is alive. A reparented proposal holds the revision its\nparent proposal now lives in. The parent's CommittedId and root hash are\nread from the held revision.\n\nA new ProposalSource trait builds the parent from the caller's Arc, the\nway ReconstructionSource::committed_anchor does. NodeStore::new and the\nDb methods that build a proposal take that Arc, so every committed\nparent is held from the moment the proposal exists, including the\nproposal commit_with_rebase rebuilds on the latest revision.\ncommit_with_rebase reads the old parent from the proposal through\ncommitted_parent instead of looking it up by hash.\n\nBreaking changes in firewood-storage. ImmutableProposal, Propose and\nNodeStoreParent take <S, H> parameters, and NodeStoreParent::Committed\nholds an Arc of the revision. Parentable::as_nodestore_parent moves to\nProposalSource and takes the parent's Arc. NodeStore::new and\nNodeStore<Committed>::fix take an Arc of the parent. commit_reparent\ntakes the committed revision instead of its CommittedId.\ncommitted_parent replaces committed_parent_hash, and CommittedParentHash\nand empty_committed_sibling are removed. NodeStoreParent, ProposalSource\nand the CommittedNodeStore, MutableProposalNodeStore and\nImmutableProposalNodeStore aliases are exported.\n\nBreaking changes in firewood. merge_key_value_range_with_parent and\napply_change_proof_to_parent take an Arc of the parent.\n\nFixes #2245",
          "timestamp": "2026-11-28T07:34:41Z",
          "url": "https://github.com/ava-labs/firewood/commit/820df275d4c2d1f8cc9fa577622ec84113033731"
        },
        "date": 1796361258518,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - mgas/s",
            "value": 162.5249161621122,
            "unit": "mgas/s"
          },
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - ms/ggas",
            "value": 6152.902727865675,
            "unit": "ms/ggas"
          },
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - block_parse_ms/ggas",
            "value": 105.92468585554589,
            "unit": "block_parse_ms/ggas"
          },
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - block_verify_ms/ggas",
            "value": 5.5738657166647965,
            "unit": "block_verify_ms/ggas"
          },
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - block_accept_ms/ggas",
            "value": 6038.358372371687,
            "unit": "block_accept_ms/ggas"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Indian-boult",
            "username": "Indian-boult",
            "email": "64060864+Indian-boult@users.noreply.github.com"
          },
          "committer": {
            "name": "Indian-boult",
            "username": "Indian-boult",
            "email": "64060864+Indian-boult@users.noreply.github.com"
          },
          "id": "820df275d4c2d1f8cc9fa577622ec84113033731",
          "message": "fix(storage)!: keep a proposal's committed parent alive while it is open\n\nA proposal shares the nodes it did not change with its committed parent,\nand nothing held that parent. Once the parent and the revision after it\nwere reaped, the shared nodes were freed and reused, and reads through\nthe proposal returned data from later commits with no error.\n\nImmutableProposal, Propose and NodeStoreParent are generic over storage\nand hash mode, like Recon and Reconstructed. NodeStoreParent::Committed\nholds the parent revision's Arc, so reaping stops at that revision while\nthe proposal is alive. A reparented proposal holds the revision its\nparent proposal now lives in. The parent's CommittedId and root hash are\nread from the held revision.\n\nA new ProposalSource trait builds the parent from the caller's Arc, the\nway ReconstructionSource::committed_anchor does. NodeStore::new and the\nDb methods that build a proposal take that Arc, so every committed\nparent is held from the moment the proposal exists, including the\nproposal commit_with_rebase rebuilds on the latest revision.\ncommit_with_rebase reads the old parent from the proposal through\ncommitted_parent instead of looking it up by hash.\n\nBreaking changes in firewood-storage. ImmutableProposal, Propose and\nNodeStoreParent take <S, H> parameters, and NodeStoreParent::Committed\nholds an Arc of the revision. Parentable::as_nodestore_parent moves to\nProposalSource and takes the parent's Arc. NodeStore::new and\nNodeStore<Committed>::fix take an Arc of the parent. commit_reparent\ntakes the committed revision instead of its CommittedId.\ncommitted_parent replaces committed_parent_hash, and CommittedParentHash\nand empty_committed_sibling are removed. NodeStoreParent, ProposalSource\nand the CommittedNodeStore, MutableProposalNodeStore and\nImmutableProposalNodeStore aliases are exported.\n\nBreaking changes in firewood. merge_key_value_range_with_parent and\napply_change_proof_to_parent take an Arc of the parent.\n\nFixes #2245",
          "timestamp": "2026-11-28T07:34:41Z",
          "url": "https://github.com/ava-labs/firewood/commit/820df275d4c2d1f8cc9fa577622ec84113033731"
        },
        "date": 1796361442946,
        "tool": "customBiggerIsBetter",
        "benches": [
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - mgas/s",
            "value": 158.20963307133778,
            "unit": "mgas/s"
          },
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - ms/ggas",
            "value": 6320.727635776093,
            "unit": "ms/ggas"
          },
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - block_parse_ms/ggas",
            "value": 115.81998167225561,
            "unit": "block_parse_ms/ggas"
          },
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - block_verify_ms/ggas",
            "value": 6.680821314939909,
            "unit": "block_verify_ms/ggas"
          },
          {
            "name": "BenchmarkReexecuteRange/[40000001,41000000]-Config-firewood-Runner-avago-runner-i4i-2xlarge-local-ssd - block_accept_ms/ggas",
            "value": 6193.720064756556,
            "unit": "block_accept_ms/ggas"
          }
        ]
      }
    ]
  }
}