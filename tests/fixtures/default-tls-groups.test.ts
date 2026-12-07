import net from 'node:net';
import tls from 'node:tls';
import { describe, expect, it } from 'vitest';

// IANA TLS Supported Groups. Names are the ones OpenSSL and Node print.
const X25519MLKEM768 = 0x11ec;
const X25519 = 0x001d;
const SECP256R1 = 0x0017;
const SECP384R1 = 0x0018;
const TLS_1_2 = 0x0303;
const TLS_1_3 = 0x0304;

interface DefaultClientHello {
  groups: number[];
  versions: number[];
}

function readClientHello(record: Buffer): DefaultClientHello {
  if (record.length < 5 || record[0] !== 22) {
    throw new Error('expected a TLS handshake record');
  }
  const recordLength = record.readUInt16BE(3);
  const handshake = record.subarray(5, 5 + recordLength);
  if (handshake.length < 4 || handshake[0] !== 1) {
    throw new Error('expected a ClientHello');
  }

  let offset = 4;
  const need = (bytes: number) => {
    if (offset + bytes > handshake.length) {
      throw new Error('truncated ClientHello');
    }
  };

  need(2 + 32);
  offset += 2 + 32;
  need(1);
  const sessionIdLength = handshake[offset] ?? 0;
  offset += 1;
  need(sessionIdLength + 2);
  offset += sessionIdLength;
  const cipherSuitesLength = handshake.readUInt16BE(offset);
  offset += 2;
  need(cipherSuitesLength + 1);
  offset += cipherSuitesLength;
  const compressionLength = handshake[offset] ?? 0;
  offset += 1;
  need(compressionLength + 2);
  offset += compressionLength;
  const extensionsLength = handshake.readUInt16BE(offset);
  offset += 2;
  need(extensionsLength);
  const extensionsEnd = offset + extensionsLength;

  const groups: number[] = [];
  const versions: number[] = [];
  while (offset + 4 <= extensionsEnd) {
    const type = handshake.readUInt16BE(offset);
    const length = handshake.readUInt16BE(offset + 2);
    const dataEnd = offset + 4 + length;
    if (dataEnd > extensionsEnd) {
      throw new Error('truncated ClientHello extension');
    }
    const data = handshake.subarray(offset + 4, dataEnd);
    if (type === 10) {
      const listLength = data.readUInt16BE(0);
      for (let index = 2; index + 1 < 2 + listLength; index += 2) {
        groups.push(data.readUInt16BE(index));
      }
    } else if (type === 43) {
      const listLength = data[0] ?? 0;
      for (let index = 1; index + 1 < 1 + listLength; index += 2) {
        versions.push(data.readUInt16BE(index));
      }
    }
    offset = dataEnd;
  }

  return { groups, versions };
}

function captureDefaultClientHello(): Promise<Buffer> {
  return new Promise((resolve, reject) => {
    let client: tls.TLSSocket | undefined;
    let accepted: net.Socket | undefined;
    const server = net.createServer((socket) => {
      accepted = socket;
      const chunks: Buffer[] = [];
      socket.on('error', () => {});
      socket.on('data', (chunk: Buffer) => {
        chunks.push(chunk);
        const buf = Buffer.concat(chunks);
        if (buf.length < 5 || buf[0] !== 22) return;
        const recordLength = buf.readUInt16BE(3);
        if (buf.length < 5 + recordLength) return;
        clearTimeout(timer);
        socket.destroy();
        client?.destroy();
        server.close();
        resolve(buf.subarray(0, 5 + recordLength));
      });
    });

    const fail = (error: Error) => {
      clearTimeout(timer);
      accepted?.destroy();
      client?.destroy();
      server.close();
      reject(error);
    };

    const timer = setTimeout(() => {
      fail(new Error('timed out waiting for the default ClientHello'));
    }, 5000);

    server.on('error', fail);
    server.listen(0, '127.0.0.1', () => {
      const address = server.address();
      if (address === null || typeof address === 'string') {
        fail(new Error('test server did not bind a TCP port'));
        return;
      }
      // Host, port, and certificate checking only. No cipher list and no group list.
      // The peer is a loopback TCP listener with no certificate. This flag only
      // lets the client finish writing a ClientHello; the handshake never completes.
      client = tls.connect({
        host: '127.0.0.1',
        port: address.port,
        // codeql[js/disabling-certificate-validation]
        rejectUnauthorized: false,
      });
      client.on('error', () => {});
    });
  });
}

describe('default TLS groups', () => {
  it('offers X25519MLKEM768 and keeps classical groups and TLS 1.2', async () => {
    expect(tls.DEFAULT_ECDH_CURVE).toBe('auto');
    expect(tls.DEFAULT_MIN_VERSION).toBe('TLSv1.2');
    expect(tls.DEFAULT_MAX_VERSION).toBe('TLSv1.3');

    const hello = readClientHello(await captureDefaultClientHello());

    expect(hello.groups).toContain(X25519MLKEM768);
    expect(hello.groups).toContain(X25519);
    expect(hello.groups).toContain(SECP256R1);
    expect(hello.groups).toContain(SECP384R1);
    expect(hello.versions).toContain(TLS_1_3);
    expect(hello.versions).toContain(TLS_1_2);
  });
});
