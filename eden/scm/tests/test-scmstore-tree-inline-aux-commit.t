#require no-eden

  $ setconfig push.edenapi=true
  $ setconfig scmstore.tree-metadata-mode=always
  $ setconfig scmstore.fetch-tree-aux-data=true scmstore.store-tree-aux-data=true
  $ setconfig scmstore.tree-inline-aux-write=true

  $ newserver server

  $ newclientrepo client server
  $ drawdag <<EOS
  > A # A/dir/foo = foo
  >   # A/dir/bar = bar
  >   # A/dir/sub/baz = baz
  > EOS
  $ sl push -qr $A --to main --create

  $ newclientrepo client2 server
  $ sl pull -qr $A
  $ sl goto -q $A

The fetched tree carries aux data for every child:
  $ sl debugscmstore --mode tree -r $A dir --store-model
  Tree 'dir' entries
    (PathComponent("bar"), HgId("a324b8bf63f7d56de9d36f8747e3b68a72a4d968"), File(Regular))
    (PathComponent("foo"), HgId("49d8cbb15ce257920447006b46978b7af980a979"), File(Regular))
    (PathComponent("sub"), HgId("e4a650428012d7f8e7b12d71bd8b633f4cb99bfc"), Directory)
  Tree 'dir' file aux
    (HgId("49d8cbb15ce257920447006b46978b7af980a979"), FileAuxData { total_size: 3, sha1: Sha1("0beec7b5ea3f0fdbc95d0dd47f3c5bc275da8a33"), blake3: Blake3("29b9cb87c1ac3fd85f385e97eed4ba6b0bc64435cc1985815d2bef6cde472233"), file_header_metadata: Some(b"") })
    (HgId("a324b8bf63f7d56de9d36f8747e3b68a72a4d968"), FileAuxData { total_size: 3, sha1: Sha1("62cdb7020ff920e5aa642c3d4066950dd1f01f4d"), blake3: Blake3("0f6cb4c2a4c391b24fdbb4023e5d8c9ad7fbadaecfdc69cc801cf9d08dffd32a"), file_header_metadata: Some(b"") })
  Tree 'dir' entries with aux
    bar Some(File(FileAuxData { total_size: 3, sha1: Sha1("62cdb7020ff920e5aa642c3d4066950dd1f01f4d"), blake3: Blake3("0f6cb4c2a4c391b24fdbb4023e5d8c9ad7fbadaecfdc69cc801cf9d08dffd32a"), file_header_metadata: Some(b"") }))
    foo Some(File(FileAuxData { total_size: 3, sha1: Sha1("0beec7b5ea3f0fdbc95d0dd47f3c5bc275da8a33"), blake3: Blake3("29b9cb87c1ac3fd85f385e97eed4ba6b0bc64435cc1985815d2bef6cde472233"), file_header_metadata: Some(b"") }))
    sub Some(Tree(DirectoryMetadata { augmented_manifest_id: Blake3("5872ffac92eec31debb10d1350e03c78e9282e3f6ec4bd5b6c4519c97ec0ef81"), augmented_manifest_size: 206 }))

A commit that changes one file rewrites "dir"; its new tree keeps the aux data
of the children the commit did not touch:
  $ echo changed > dir/foo
  $ sl commit -qm change
  $ sl debugscmstore --mode tree -r . dir --store-model --fetch-mode LOCAL
  Tree 'dir' entries
    (PathComponent("bar"), HgId("a324b8bf63f7d56de9d36f8747e3b68a72a4d968"), File(Regular))
    (PathComponent("foo"), HgId("bc56e918850dfc1518477c712774dd2edfcae2be"), File(Regular))
    (PathComponent("sub"), HgId("e4a650428012d7f8e7b12d71bd8b633f4cb99bfc"), Directory)
  Tree 'dir' file aux
    (HgId("a324b8bf63f7d56de9d36f8747e3b68a72a4d968"), FileAuxData { total_size: 3, sha1: Sha1("62cdb7020ff920e5aa642c3d4066950dd1f01f4d"), blake3: Blake3("0f6cb4c2a4c391b24fdbb4023e5d8c9ad7fbadaecfdc69cc801cf9d08dffd32a"), file_header_metadata: Some(b"") })
  Tree 'dir' entries with aux
    bar Some(File(FileAuxData { total_size: 3, sha1: Sha1("62cdb7020ff920e5aa642c3d4066950dd1f01f4d"), blake3: Blake3("0f6cb4c2a4c391b24fdbb4023e5d8c9ad7fbadaecfdc69cc801cf9d08dffd32a"), file_header_metadata: Some(b"") }))
    foo None
    sub Some(Tree(DirectoryMetadata { augmented_manifest_id: Blake3("5872ffac92eec31debb10d1350e03c78e9282e3f6ec4bd5b6c4519c97ec0ef81"), augmented_manifest_size: 206 }))

Without the write knob a local commit records no aux data:
  $ echo again > dir/bar
  $ sl commit -qm again --config scmstore.tree-inline-aux-write=false
  $ sl debugscmstore --mode tree -r . dir --store-model --fetch-mode LOCAL
  Tree 'dir' entries
    (PathComponent("bar"), HgId("d06d95a5f0ed419273a3bb526760267f6c5b658a"), File(Regular))
    (PathComponent("foo"), HgId("bc56e918850dfc1518477c712774dd2edfcae2be"), File(Regular))
    (PathComponent("sub"), HgId("e4a650428012d7f8e7b12d71bd8b633f4cb99bfc"), Directory)
  Tree 'dir' file aux
  Tree 'dir' entries with aux
    bar None
    foo None
    sub None
