/**
 * fb303.thrift
 *
 * Copyright (c) 2006-present, Facebook, Inc.
 * Distributed under the Thrift Software License
 *
 * See accompanying file LICENSE or visit the Thrift site at:
 * http://developers.facebook.com/thrift/
 *
 *
 * Definition of common Facebook data types and status reporting mechanisms
 * common to all Facebook services. In some cases, these methods are
 * provided in the base implementation, and in other cases they simply define
 * methods that inheriting applications should implement (i.e. status report)
 *
 * @author Mark Slee <mcslee@facebook.com>
 */

namespace cpp facebook.fb303

include "fb303/thrift/fb303_core.thrift"

/**
 * Common status reporting mechanism across all services
 */
typedef fb303_core.fb303_status fb_status

/**
 * Standard base service. getStatus, the counter, option and exported-value
 * methods, and aliveSince come from fb303_core.BaseService.
 */
service FacebookService extends fb303_core.BaseService {
  /**
   * Suggest a shutdown to the server
   */
  oneway void shutdown();

  /**
   * Returns the pid of the process
   */
  i64 getPid();
}
