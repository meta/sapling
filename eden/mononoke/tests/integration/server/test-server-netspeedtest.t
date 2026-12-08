# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

#testcases http2 http1

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ SLAPI_PORT="$(monolode port slapi)"

Check Download
  $ sslcurlas client0 --header "x-netspeedtest-nbytes: 1337" -f https://localhost:$SLAPI_PORT/netspeedtest > output
  $ wc -c output
  1337

Check Upload
#if http2
  $ sslcurlas client0 -i --request POST --header "expect:" https://localhost:$SLAPI_PORT/netspeedtest --data-binary @$TESTTMP/output 2>/dev/null | dos2unix
  HTTP/2 200 
  x-mononoke-host: * (glob)
  date: * (glob)
  
#else
  $ sslcurlas client0 -i --request POST --header "expect:" https://localhost:$SLAPI_PORT/netspeedtest --http1.1 --data-binary @$TESTTMP/output 2>/dev/null | dos2unix
  HTTP/1.1 200 OK
  x-mononoke-host: * (glob)
  content-length: 0
  date: * (glob)
  
#endif

Check Wrong Request
#if http2
  $ sslcurlas client0 -i https://localhost:$SLAPI_PORT/netspeedtest | dos2unix
  HTTP/2 400 
  date: * (glob)
  content-length: 86
  
  Invalid NetSpeedTest request: Request is invalid: Missing x-netspeedtest-nbytes header (no-eol)
#else
  $ sslcurlas client0 -i https://localhost:$SLAPI_PORT/netspeedtest --http1.1 | dos2unix
  HTTP/1.1 400 Bad Request
  content-length: 86
  date: * (glob)
  
  Invalid NetSpeedTest request: Request is invalid: Missing x-netspeedtest-nbytes header (no-eol)
#endif

#if http2
Check Invalid x-netspeedtest-nbytes header value
  $ sslcurlas client0 -i --header "x-netspeedtest-nbytes: not-even-hex" https://localhost:$SLAPI_PORT/netspeedtest | dos2unix
  HTTP/2 400 
  date: * (glob)
  content-length: 133
  
  Invalid NetSpeedTest request: Request is invalid: Invalid x-netspeedtest-nbytes header (invalid usize): invalid digit found in string (no-eol)
#else
Check Invalid x-netspeedtest-nbytes header value
  $ sslcurlas client0 -i --header "x-netspeedtest-nbytes: not-even-hex" https://localhost:$SLAPI_PORT/netspeedtest --http1.1 | dos2unix
  HTTP/1.1 400 Bad Request
  content-length: 133
  date: * (glob)
  
  Invalid NetSpeedTest request: Request is invalid: Invalid x-netspeedtest-nbytes header (invalid usize): invalid digit found in string (no-eol)
#endif

Check persistent http connection with GET
  $ sslcurlas client0 -v --header "x-netspeedtest-nbytes: 1337" -f https://localhost:$SLAPI_PORT/netspeedtest https://localhost:$SLAPI_PORT/netspeedtest 2>&1 | grep -o "Re-using existing connection"
  Re-using existing connection

Check persistent http connection with POST
  $ sslcurlas client0 --request POST -v -f https://localhost:$SLAPI_PORT/netspeedtest https://localhost:$SLAPI_PORT/netspeedtest --data-binary @$TESTTMP/output 2>&1 | grep -o "Re-using existing connection"
  Re-using existing connection
