import { createRouter, createWebHistory } from 'vue-router'
import { useSession } from './stores/session'

export const router = createRouter({
  history: createWebHistory(),
  routes: [
    { path: '/login', name: 'login', component: () => import('./views/LoginView.vue'), meta: { public: true } },
    { path: '/open', name: 'open', component: () => import('./views/OpenView.vue') },
    {
      path: '/',
      component: () => import('./views/AppShell.vue'),
      children: [
        { path: '', name: 'home', component: () => import('./views/HomeView.vue') },
        { path: 'new', name: 'new', component: () => import('./views/NewInstanceView.vue') },
        { path: 'notifications', name: 'notifications', component: () => import('./views/NotificationsView.vue') },
        { path: 'accounts', name: 'accounts', component: () => import('./views/AccountsView.vue') },
        { path: 'nodes', name: 'nodes', component: () => import('./views/NodesView.vue') },
        { path: 'im', name: 'im', component: () => import('./views/ImView.vue') },
        { path: 'audit', name: 'audit', component: () => import('./views/AuditView.vue') },
        { path: 'archived', name: 'archived', component: () => import('./views/ArchivedView.vue') },
        {
          path: 'i/:id',
          component: () => import('./views/InstanceView.vue'),
          props: true,
          children: [
            { path: '', name: 'conversation', component: () => import('./views/ConversationTab.vue') },
            { path: 'overview', name: 'overview', component: () => import('./views/OverviewTab.vue') },
            { path: 'jobs', name: 'jobs', component: () => import('./views/JobsTab.vue') },
            { path: 'memory', name: 'memory', component: () => import('./views/MemoryTab.vue') },
            { path: 'settings', name: 'settings', component: () => import('./views/SettingsTab.vue') },
          ],
        },
      ],
    },
    { path: '/:rest(.*)*', redirect: '/' },
  ],
})

router.beforeEach(async (to) => {
  if (to.meta.public) return true
  const session = useSession()
  if (!session.info?.authenticated) {
    try {
      const s = await session.load()
      if (s.authenticated) return true
    } catch {
      // 连接失败时仍去登录页，那里显示错误。
    }
    return { name: 'login', query: to.fullPath !== '/' ? { next: to.fullPath } : {} }
  }
  return true
})
