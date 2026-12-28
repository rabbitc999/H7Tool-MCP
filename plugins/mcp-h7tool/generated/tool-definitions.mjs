// Generated from the h7tool_mcp MCP tools/list response by scripts/build.mjs.
// Do not edit by hand; rebuild after changing the Rust tool schemas.

export const tools = [
  {
    "name": "bridge_status",
    "description": "Enumerate native Windows HID devices and show bridge configuration",
    "inputSchema": {
      "type": "object",
      "properties": {},
      "required": [],
      "additionalProperties": false
    }
  },
  {
    "name": "tool_status",
    "description": "Read H7-TOOL identity, firmware version and measurements via Modbus function 03",
    "inputSchema": {
      "type": "object",
      "properties": {},
      "required": [],
      "additionalProperties": false
    }
  },
  {
    "name": "tool_registers",
    "description": "Read 1..60 tool holding registers",
    "inputSchema": {
      "type": "object",
      "properties": {
        "address": {
          "type": "string",
          "pattern": "^0x[0-9A-Fa-f]{1,4}$"
        },
        "count": {
          "type": "integer",
          "minimum": 1,
          "maximum": 60
        }
      },
      "required": [
        "address",
        "count"
      ],
      "additionalProperties": false
    }
  },
  {
    "name": "read_memory",
    "description": "Read bounded target memory using pg_read_mem; pg_init may initialize the debug interface",
    "inputSchema": {
      "type": "object",
      "properties": {
        "address": {
          "type": "string",
          "pattern": "^0x[0-9A-Fa-f]{1,8}$"
        },
        "length": {
          "type": "integer",
          "minimum": 1
        }
      },
      "required": [
        "address",
        "length"
      ],
      "additionalProperties": false
    }
  },
  {
    "name": "target_probe",
    "description": "Probe configured target addresses; defaults assume STM32H7. Initializes the debug interface",
    "inputSchema": {
      "type": "object",
      "properties": {},
      "required": [],
      "additionalProperties": false
    }
  },
  {
    "name": "target_identity",
    "description": "Read configured target IDCODE, CPUID and UID (STM32H7 by default)",
    "inputSchema": {
      "type": "object",
      "properties": {},
      "required": [],
      "additionalProperties": false
    }
  },
  {
    "name": "device_info",
    "description": "Read H7-TOOL hardware info, TVCC voltage, 10 analog channels and 10 ADC channels via firmware V2.34 read-only Lua APIs (get_hard_info/get_tvcc/read_analog/read_adc)",
    "inputSchema": {
      "type": "object",
      "properties": {},
      "required": [],
      "additionalProperties": false
    }
  },
  {
    "name": "swd_status",
    "description": "Read-only SWD DAP status via swd_CheckDAP and pg_swd RDP/RAP register reads. Never writes DP/AP registers, resets the target or starts flashing",
    "inputSchema": {
      "type": "object",
      "properties": {},
      "required": [],
      "additionalProperties": false
    }
  },
  {
    "name": "channel_transact",
    "description": "Send one firmware 2.34 function 0x66 data-channel request and return the matching response frame. Framing is derived from static analysis of PC 2.3.4; channel side effects are not verified on hardware, so use dry_run first",
    "inputSchema": {
      "type": "object",
      "properties": {
        "channel": {
          "type": "integer",
          "minimum": 0,
          "maximum": 65535,
          "description": "Channel id: 0/1 flash data, 2/3/6/7/8 upload, 0x100-0x102/0x201/0x203/0x204/0x210/0x211 programmer read-back, 0x200/0x202 control, 0x300 DAP console exchange"
        },
        "field_a": {
          "type": "string",
          "pattern": "^0x[0-9A-Fa-f]{1,8}$",
          "default": "0x0",
          "description": "Host buffer cookie (fieldA) echoed back by firmware; firmware never dereferences it"
        },
        "length": {
          "type": "integer",
          "minimum": 0,
          "maximum": 16368,
          "description": "Inline body size for upload/DAP channels (must equal body bytes), or declared read length for download/control channels"
        },
        "body_text": {
          "type": "string",
          "description": "Inline UTF-8 body for channels 2/3/0x212/0x213/0x300. Do not combine with body_hex"
        },
        "body_hex": {
          "type": "string",
          "description": "Inline hex body for channels 2/3/0x212/0x213/0x300. Do not combine with body_text"
        },
        "timeout_ms": {
          "type": "integer",
          "minimum": 100,
          "maximum": 60000,
          "default": 8000
        },
        "dry_run": {
          "type": "boolean",
          "default": false,
          "description": "Validate and return the encoded request frame without opening the hardware"
        }
      },
      "required": [
        "channel"
      ],
      "additionalProperties": false
    }
  },
  {
    "name": "uart_transact",
    "description": "Configure one H7-TOOL UART channel, optionally send a short payload, and read a bounded response window.",
    "inputSchema": {
      "type": "object",
      "properties": {
        "channel": {
          "type": "integer",
          "minimum": 1,
          "maximum": 8,
          "default": 1,
          "description": "Lua UART port. H7-TOOL UART1 uses 1; UART2 D0/D1 uses 7."
        },
        "baudrate": {
          "type": "integer",
          "minimum": 1200,
          "maximum": 3000000,
          "default": 115200
        },
        "parity": {
          "type": "integer",
          "enum": [
            0,
            1,
            2
          ],
          "default": 0
        },
        "data_bits": {
          "type": "integer",
          "enum": [
            7,
            8
          ],
          "default": 8
        },
        "stop_bits": {
          "type": "integer",
          "enum": [
            1,
            2
          ],
          "default": 1
        },
        "send_text": {
          "type": "string",
          "description": "UTF-8 text payload to send. Do not combine with send_hex."
        },
        "send_hex": {
          "type": "string",
          "description": "Hex byte payload such as '48 37 0D 0A'. Do not combine with send_text."
        },
        "rx_length": {
          "type": "integer",
          "minimum": 0,
          "maximum": 1024,
          "default": 256
        },
        "timeout_ms": {
          "type": "integer",
          "minimum": 1,
          "maximum": 10000,
          "default": 500
        },
        "dry_run": {
          "type": "boolean",
          "default": false,
          "description": "Validate and return the Lua plan without opening the hardware."
        }
      },
      "additionalProperties": false
    }
  },
  {
    "name": "rtt_read",
    "description": "Find or use a SEGGER RTT control block on the target, then read a bounded window from one up-buffer channel.",
    "inputSchema": {
      "type": "object",
      "properties": {
        "address": {
          "type": "string",
          "pattern": "^0x[0-9A-Fa-f]+$",
          "description": "Optional known RTT control-block address."
        },
        "ranges": {
          "type": "array",
          "items": {
            "type": "object",
            "properties": {
              "address": {
                "type": "string",
                "pattern": "^0x[0-9A-Fa-f]+$"
              },
              "length": {
                "type": "integer",
                "minimum": 1,
                "maximum": 2097152
              }
            },
            "required": [
              "address",
              "length"
            ],
            "additionalProperties": false
          }
        },
        "channel": {
          "type": "integer",
          "minimum": 0,
          "maximum": 15,
          "default": 0
        },
        "max_bytes": {
          "type": "integer",
          "minimum": 1,
          "maximum": 2048,
          "default": 512
        },
        "consume": {
          "type": "boolean",
          "default": false,
          "description": "When true, advance the RTT read offset after a successful read."
        }
      },
      "additionalProperties": false
    }
  },
  {
    "name": "can_transact",
    "description": "Open H7-TOOL CAN/CAN-FD with bounded parameters and transmit one bounded frame payload.",
    "inputSchema": {
      "type": "object",
      "properties": {
        "mode": {
          "type": "integer",
          "enum": [
            0,
            1,
            2
          ],
          "default": 0
        },
        "fifo_len": {
          "type": "integer",
          "minimum": 0,
          "maximum": 64,
          "default": 8
        },
        "bitrate": {
          "type": "integer",
          "minimum": 1000,
          "maximum": 8000000,
          "default": 500000
        },
        "data_bitrate": {
          "type": "integer",
          "minimum": 1000,
          "maximum": 8000000
        },
        "frame_id": {
          "type": "string",
          "pattern": "^0x[0-9A-Fa-f]+$",
          "default": "0x321"
        },
        "extended": {
          "type": "boolean",
          "default": false
        },
        "remote": {
          "type": "boolean",
          "default": false
        },
        "data_hex": {
          "type": "string",
          "description": "Hex byte payload such as '01 02 03 04'. Do not combine with data_text."
        },
        "data_text": {
          "type": "string",
          "description": "UTF-8 text payload. Do not combine with data_hex."
        },
        "count": {
          "type": "integer",
          "minimum": 1,
          "maximum": 100,
          "default": 1
        },
        "interval_ms": {
          "type": "integer",
          "minimum": 0,
          "maximum": 10000,
          "default": 0
        },
        "dry_run": {
          "type": "boolean",
          "default": false,
          "description": "Validate and return the Lua plan without opening the hardware."
        }
      },
      "additionalProperties": false
    }
  },
  {
    "name": "i2c_transact",
    "description": "Initialize H7-TOOL I2C, scan 7-bit addresses or perform a bounded write/read transaction.",
    "inputSchema": {
      "type": "object",
      "properties": {
        "clock_hz": {
          "type": "integer",
          "minimum": 1000,
          "maximum": 1000000,
          "default": 100000
        },
        "scan": {
          "type": "boolean",
          "default": false
        },
        "address": {
          "type": "string",
          "pattern": "^0x[0-9A-Fa-f]+$",
          "default": "0x50"
        },
        "write_hex": {
          "type": "string",
          "description": "Hex bytes to write after the address write phase."
        },
        "write_text": {
          "type": "string",
          "description": "UTF-8 bytes to write after the address write phase."
        },
        "read_length": {
          "type": "integer",
          "minimum": 0,
          "maximum": 256,
          "default": 0
        },
        "dry_run": {
          "type": "boolean",
          "default": false,
          "description": "Validate and return the Lua plan without opening the hardware."
        }
      },
      "additionalProperties": false
    }
  },
  {
    "name": "spi_transact",
    "description": "Initialize H7-TOOL SPI and perform one bounded CS-selected write/read transaction.",
    "inputSchema": {
      "type": "object",
      "properties": {
        "freq_id": {
          "type": "integer",
          "minimum": 0,
          "maximum": 7,
          "default": 0,
          "description": "SPI speed index, 0..7 from low to high."
        },
        "phase": {
          "type": "integer",
          "enum": [
            0,
            1
          ],
          "default": 0
        },
        "polarity": {
          "type": "integer",
          "enum": [
            0,
            1
          ],
          "default": 0
        },
        "cs": {
          "type": "integer",
          "enum": [
            0,
            1
          ],
          "default": 0,
          "description": "H7-TOOL chip-select line: 0 for CS0, 1 for CS1."
        },
        "write_hex": {
          "type": "string",
          "description": "Hex bytes to write while CS is asserted."
        },
        "write_text": {
          "type": "string",
          "description": "UTF-8 bytes to write while CS is asserted."
        },
        "read_length": {
          "type": "integer",
          "minimum": 0,
          "maximum": 256,
          "default": 0
        },
        "delay_us": {
          "type": "integer",
          "minimum": 0,
          "maximum": 1000000,
          "default": 0,
          "description": "Delay between write and read, in microseconds."
        },
        "dry_run": {
          "type": "boolean",
          "default": false,
          "description": "Validate and return the Lua plan without opening the hardware."
        }
      },
      "additionalProperties": false
    }
  }
]
