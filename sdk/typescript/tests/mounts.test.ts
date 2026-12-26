import {expect, it} from 'vitest';
import {Hypervisor, type HostMount} from '../src/index.js';
import {gateway} from './gateway.js';
import {sample, schemas} from './contract.js';

const mounts: HostMount[] = [
  {source: '/src/app', target: '/workspace/app'},
  {source: '/src/docs', target: '/opt/docs', read_only: true},
];

const created = () => JSON.stringify({...sample(schemas.ProvisionResponse ?? {}) as object, id: 'vm-0', name: 'chosen'});

it('sends mounts and the start directory, and neither when unset', async () => {
  await gateway((_, response) => response.end(created()), async (url, received) => {
    const hv = new Hypervisor(url, 'secret');
    const bodies = () => received.filter(request => request.url === '/vms/create')
      .map(request => JSON.parse(request.body.toString()) as {mounts?: unknown; container?: {workdir?: unknown}});
    (await hv.create({image: 'busybox'})).close();
    (await hv.create({image: 'busybox', mounts: [], workdir: '/workspace/app'})).close();
    (await hv.create({image: 'busybox', mounts, workdir: '/workspace/app'})).close();
    const [plain, unmounted, mounted] = bodies();
    expect(plain).not.toHaveProperty('mounts');
    expect(plain?.container).not.toHaveProperty('workdir');
    expect(unmounted).not.toHaveProperty('mounts');
    expect(mounted?.mounts).toEqual(mounts);
    expect(mounted?.container?.workdir).toBe('/workspace/app');
    hv.close();
  });
});

it('refuses a start directory without an image before HTTP', async () => {
  await gateway((_, response) => response.end(created()), async (url, received) => {
    const hv = new Hypervisor(url, 'secret');
    await expect(hv.create({workdir: '/workspace/app'})).rejects.toThrow('workdir requires an image');
    await expect(hv.managed({workdir: '/workspace/app'})).rejects.toThrow('workdir requires an image');
    expect(received).toHaveLength(0);
    hv.close();
  });
});
